//! ADR-0109 D4/D5/D7/D13 — the delegated PRINCIPAL and every edge that enforces
//! it.
//!
//! **How a delegated token is obtained.** Always through the REAL exchange
//! (`grants_exchange_tests::xchg`), never hand-built, except where the test is
//! about a token that must NOT work (a grant with no recorded exchange, a claim
//! mismatch, a malformed `aud`): those forge a signed token with
//! [`forge`], because no exchange can produce them.
//!
//! **Which router.** Every request goes through [`crate::grants::test_router`],
//! i.e. `build_router_assembled(.., grants_live = true)`. Pinned seam: delegated
//! RECOGNITION is on exactly when that switch is on (the stock host turns it on
//! when delegation is live). The ordinary `crate::build_router` answers `401` to
//! every delegated token while it is off; `grants_tests::pr1_*` pin that and stay
//! green.
//!
//! **One test per enforcement site.** Each site in the ADR's Sites table gets a
//! test whose request is one that SUCCEEDS if only that site's guard is removed
//! (so the test goes red for that removal alone). The sites are independent
//! `if`s; the tests are independent functions. Names say which.
//!
//! **Both backends.** Loops [`backends`] (mem, fs, PostgreSQL when
//! `RESTACT_DATABASE_URL` is set). Scope any PG env to these tests (restact#255).
//!
//! **Pins where the ADR is silent** (the implementer follows them; escalate, do
//! not weaken): see `task-4-tests-report.md`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::Policy;
use crate::store::{now_unix, GrantActor, Store};
use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{backends, call, code, create, stored, token, token_with, uniq, Resp, SECRET};
use crate::tests::secrets_rig::Vault;
use crate::tests::test_support::put_secret;
use crate::wasm_exec::{NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};

// ---- state ------------------------------------------------------------------

/// What the state under test is configured with.
#[derive(Default)]
struct Cfg {
    trusted: crate::auth::TrustedHeaders,
    mcp: bool,
    reset: bool,
    reown: bool,
    checkpoint: Option<std::path::PathBuf>,
    secrets: Option<Arc<Vault>>,
}

/// A native function `probe:peek` (reports whether it was handed an
/// `Authorization` header) and a native action `probe:poke`, both public
/// (execute), plus the owner-only action `carols:poke`: registered on every state so
/// verb arms have something to reach without wasm fixtures.
fn native_probes(exec: &WasmtimeExecutor) {
    let peek: NativeHandler =
        Arc::new(|ctx| Ok(json!({"auth": ctx.header("authorization").is_some()}).to_string().into_bytes()));
    let mut spec = NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous"));
    spec.produces = Some("application/json".into());
    exec.register_native_verb("probe:peek", spec, peek);
    let poke: NativeHandler = Arc::new(|_ctx| Ok(json!({"poked": true}).to_string().into_bytes()));
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    spec.produces = Some("application/json".into());
    exec.register_native_verb("probe:poke", spec, poke);
    // An action only its owner may run, for the refusal-ordering cases.
    let theirs: NativeHandler = Arc::new(|_ctx| Ok(json!({"poked": "carol"}).to_string().into_bytes()));
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::owner_only("carol"));
    spec.produces = Some("application/json".into());
    exec.register_native_verb("carols:poke", spec, theirs);
    // Header reporters on the other paths a request reaches a native verb by: an
    // action on the verb arm, and the accessor `:get` (function) / `:update`
    // (action) of the bare object `acc`.
    for (route, kind) in
        [("probe:peekact", VerbKind::Action), ("acc:get", VerbKind::Function), ("acc:update", VerbKind::Action)]
    {
        let h: NativeHandler =
            Arc::new(|ctx| Ok(json!({"auth": ctx.header("authorization").is_some()}).to_string().into_bytes()));
        let mut spec = NativeVerbSpec::new(kind, Policy::default_for("anonymous"));
        spec.produces = Some("application/json".into());
        exec.register_native_verb(route, spec, h);
    }
}

fn build(store: Arc<dyn Store>, cfg: Cfg) -> Arc<AppState> {
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    native_probes(&exec);
    if let Some(sb) = &cfg.secrets {
        exec.set_secrets_backend(sb.clone());
    }
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), cfg.trusted);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.mcp_enabled = cfg.mcp;
    st.secrets_backend = cfg.secrets.map(|backend| backend as _);
    if cfg.reset {
        st.reset_policy = Some(crate::policy::parse_subjects(&["public".to_string()]));
    }
    if cfg.reown {
        st.reown_policy = Some(crate::policy::parse_subjects(&["public".to_string()]));
    }
    if let Some(dir) = cfg.checkpoint {
        st.checkpoint_policy = Some(crate::policy::parse_subjects(&["public".to_string()]));
        st.checkpoint_dir = dir;
    }
    Arc::new(st)
}

fn st_of(store: &Arc<dyn Store>) -> Arc<AppState> {
    build(store.clone(), Cfg::default())
}

// ---- requests ---------------------------------------------------------------

async fn raw(router: axum::Router, req: Request<Body>) -> Resp {
    let resp = router.oneshot(req).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

/// As `grants_tests::send`, with extra request headers.
async fn send_h(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    hs: &[(&str, &str)],
    body: Option<Value>,
) -> Resp {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (k, v) in hs {
        b = b.header(*k, *v);
    }
    let body = match body {
        Some(v) => {
            b = b.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    raw(crate::grants::test_router(st), b.body(body).expect("request")).await
}

fn bound(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{what}: want 403 delegation-bound, got {}: {}", r.status, r.text);
    assert_eq!(code(r), "delegation-bound", "{what}: {}", r.text);
    // Only the actor-of-a-live-grant refusal names grants.
    assert!(r.json.get("restact_bound_by").is_none(), "{what}: {}", r.text);
}

fn unauth(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{what}: want 401, got {}: {}", r.status, r.text);
}

/// A policy-level refusal: 403 or 404 (the data plane hides what a caller may not
/// read), and never the delegation code.
fn denied_by_policy(r: &Resp, what: &str) {
    assert!(
        matches!(r.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "{what}: want the ceiling's 403/404, got {}: {}",
        r.status,
        r.text
    );
    assert_ne!(
        code(r),
        "delegation-bound",
        "{what}: the ceiling is ordinary policy, not the grant's bound: {}",
        r.text
    );
}

/// Alice-style private object: owner-only on every verb.
async fn mine(st: &Arc<AppState>, tok: &str) -> String {
    let obj = uniq("ws");
    let r = call(
        st,
        "PUT",
        &format!("/act/{obj}"),
        Some(tok),
        Some(json!({"k": "v", "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: {}", r.text);
    obj
}

/// Object owned by `tok`'s subject, readable by `readers` (matcher strings) too.
async fn readable_by(st: &Arc<AppState>, tok: &str, readers: &[&str]) -> String {
    let obj = uniq("ws");
    let mut read = vec!["owner".to_string()];
    read.extend(readers.iter().map(|s| s.to_string()));
    let r = call(
        st,
        "PUT",
        &format!("/act/{obj}"),
        Some(tok),
        Some(json!({"k": "v", "$policy": {"read": read, "write": ["owner"], "delete": ["owner"]}})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: {}", r.text);
    obj
}

/// A REAL delegated token: `subject_tok` creates a grant naming `actor`; the actor
/// exchanges it. Returns (grant id, delegated token).
async fn deleg(st: &Arc<AppState>, subject_tok: &str, actor: &str, extra: Value) -> (String, String) {
    let g = create(st, subject_tok, actor, extra).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let r = ok(xchg(st, &id, &token(actor), ACCESS_TYPE).await);
    (id, r.json["access_token"].as_str().expect("access_token").to_string())
}

fn ro() -> Value {
    json!({"read_only": true})
}
fn wr() -> Value {
    json!({"read_only": false})
}

/// A signed delegated-shaped token no exchange issued.
fn forge(sub: &str, actor: &str, grant: &str) -> String {
    let now = now_unix();
    crate::auth::mint_hs256(
        &json!({"sub": sub, "aud": crate::auth::DELEGATED_AUD, "act": {"sub": actor}, "grant": grant, "iat": now, "exp": now + 600}),
        SECRET,
    )
}

// =========================================================================
// D4 - recognition, per-request liveness
// =========================================================================

/// D4 step 3, the happy path: a real delegated token is authenticated as the
/// SUBJECT. Alice's owner-only object reads 200 for the delegated token (GET and
/// HEAD), and bob's own bearer cannot read it. Kills: no recognition (401), a
/// principal built as the actor, a principal without the subject.
async fn d4_a_delegated_token_acts_as_the_subject() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&st, &token(&alice)).await;
        let (_g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        let uri = format!("/act/{obj}");
        let r = call(&st, "GET", &uri, Some(&dt), None).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        assert_eq!(r.json["k"], json!("v"), "[{n}] {}", r.text);
        assert_eq!(call(&st, "HEAD", &uri, Some(&dt), None).await.status, StatusCode::OK, "[{n}] HEAD");
        denied_by_policy(&call(&st, "GET", &uri, Some(&token(&bob)), None).await, "bob's own bearer");
    }
}

/// M5: the same, for a CLIENT actor (D8): the token's `act.sub` is the client id,
/// which `GrantRecord::actor_id` must match. Kills: a client-actor id that never
/// matches (every client-actor delegated token 401).
async fn d4_a_client_actor_delegated_token_acts_as_the_subject() {
    let _g = crate::tests::grants_exchange_tests::client_lock().await;
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let alice = uniq("alice");
        let obj = mine(&st, &token(&alice)).await;
        let (gid, secret, _cid) = crate::tests::grants_exchange_tests::signed_in(&st, &token(&alice)).await;
        assert!(
            matches!(stored(&b.store, &gid).expect("stored").actor, GrantActor::Client { .. }),
            "[{n}] a client grant"
        );
        let r = ok(xchg(&st, &gid, &secret, crate::tests::grants_exchange_tests::SECRET_TYPE).await);
        let dt = r.json["access_token"].as_str().expect("access_token").to_string();
        let r = call(&st, "GET", &format!("/act/{obj}"), Some(&dt), None).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] client-actor token acts as the subject: {}", r.text);
        assert_eq!(r.json["k"], json!("v"), "[{n}] {}", r.text);
    }
}

/// DELEG-REVOKE: an unexpired token is `401` on its NEXT request after `DELETE`
/// of the grant. No cache (reference `revocationLatencySeconds` = 0). Kills: a
/// token trusted without a grant lookup; a cached live state.
async fn deleg_revoke_makes_the_next_request_401() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&st, &token(&alice)).await;
        let (g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        let uri = format!("/act/{obj}");
        assert_eq!(call(&st, "GET", &uri, Some(&dt), None).await.status, StatusCode::OK, "[{n}] live");
        assert_eq!(
            call(&st, "DELETE", &format!("/act/tokens/grants/{g}"), Some(&token(&alice)), None).await.status,
            StatusCode::NO_CONTENT
        );
        unauth(&call(&st, "GET", &uri, Some(&dt), None).await, &format!("[{n}] after DELETE"));
        // The other leg of the same site: a grant that is simply absent from the store.
        let (g2, dt2) = deleg(&st, &token(&alice), &bob, ro()).await;
        assert_eq!(call(&st, "GET", &uri, Some(&dt2), None).await.status, StatusCode::OK, "[{n}] live 2");
        b.store.delete_grant(&g2).expect("delete_grant");
        unauth(&call(&st, "GET", &uri, Some(&dt2), None).await, &format!("[{n}] grant row gone"));
    }
}

/// DELEG-EXPIRE: an unexpired token (900 s) is `401` once its GRANT has expired.
/// Kills: a check of the token's own `exp` only.
async fn deleg_expire_makes_the_next_request_401() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&st, &token(&alice)).await;
        let (g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        let uri = format!("/act/{obj}");
        assert_eq!(call(&st, "GET", &uri, Some(&dt), None).await.status, StatusCode::OK, "[{n}] live");
        let mut rec = stored(&b.store, &g).expect("grant");
        rec.expires_at = now_unix().saturating_sub(1);
        b.store.put_grant(&rec).expect("expire the grant");
        unauth(&call(&st, "GET", &uri, Some(&dt), None).await, &format!("[{n}] grant expired"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn d4_a_delegated_client_makes_next_cases() {
    crate::tests::test_support::run_async_cases!(
        d4_a_delegated_token_acts_as_the_subject,
        d4_a_client_actor_delegated_token_acts_as_the_subject,
        deleg_revoke_makes_the_next_request_401,
        deleg_expire_makes_the_next_request_401,
    );
}

/// D4 step 2: a grant with NO recorded exchange is not
/// live for authentication. A signed token naming it gets `401`, whatever else
/// matches (subject, actor, id, `exp`). Kills: removing the `exchanged_at` check.
async fn d4_a_grant_with_no_recorded_exchange_is_401() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&st, &token(&alice)).await;
        // Control first: a real exchange of another grant works, so this test is
        // red until recognition exists, and its 401 below is about the exchange.
        let (_g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        let uri = format!("/act/{obj}");
        assert_eq!(call(&st, "GET", &uri, Some(&dt), None).await.status, StatusCode::OK, "[{n}] control");

        let g = create(&st, &token(&alice), &bob, ro()).await["id"].as_str().unwrap().to_string();
        assert!(stored(&b.store, &g).unwrap().exchanged_at.is_none());
        let t = forge(&alice, &bob, &g);
        let r = call(&st, "GET", &uri, Some(&t), None).await;
        unauth(&r, &format!("[{n}] never exchanged"));
        assert_eq!(code(&r), "unauthorized", "[{n}] {}", r.text);
    }
}

/// The restore case: a grant that WAS exchanged, then
/// restored from a backup that does not show the exchange, serves no delegated
/// request: the real, previously good token is `401`. Kills: a check that trusts
/// an earlier exchange (or a cached copy), "removing D4's refusal fails a restore
/// test".
async fn d4_restore_without_the_exchange_refuses_a_previously_good_token() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&st, &token(&alice)).await;
        let (g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        let uri = format!("/act/{obj}");
        assert_eq!(call(&st, "GET", &uri, Some(&dt), None).await.status, StatusCode::OK, "[{n}] live");
        let mut rec = stored(&b.store, &g).unwrap();
        rec.exchanged_at = None;
        b.store.put_grant(&rec).expect("simulate the restore");
        unauth(&call(&st, "GET", &uri, Some(&dt), None).await, &format!("[{n}] restored without exchange"));
        // And it comes back the moment the exchange is shown (no sticky cache).
        rec.exchanged_at = Some(now_unix());
        b.store.put_grant(&rec).unwrap();
        assert_eq!(
            call(&st, "GET", &uri, Some(&dt), None).await.status,
            StatusCode::OK,
            "[{n}] exchange visible again"
        );
    }
}

/// D4 step 2, the equalities and the fail-closed shapes. Each is `401`:
/// `grant.subject != sub`, `grant.actor != act.sub`, an unknown grant id, a grant
/// carrying stored `prefixes`, a token past its own `exp`, a delegated `aud` with
/// no `act` / no `grant` / a non-object `act`, and a delegated-looking token signed
/// with another key. A delegated `aud` must NEVER fall through to an ordinary
/// bearer for `sub`. Kills: each comparison dropped; any fall-through.
async fn d4_each_mismatch_and_malformed_shape_is_401() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob, carol) = (uniq("alice"), uniq("bob"), uniq("carol"));
        let obj = mine(&st, &token(&alice)).await;
        let uri = format!("/act/{obj}");
        let (g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        assert_eq!(call(&st, "GET", &uri, Some(&dt), None).await.status, StatusCode::OK, "[{n}] control");

        // subject drift
        let mut rec = stored(&b.store, &g).unwrap();
        let orig = rec.clone();
        rec.subject = carol.clone();
        b.store.put_grant(&rec).unwrap();
        unauth(&call(&st, "GET", &uri, Some(&dt), None).await, &format!("[{n}] subject != sub"));
        // actor drift
        let mut rec = orig.clone();
        rec.actor = GrantActor::Principal { sub: carol.clone() };
        b.store.put_grant(&rec).unwrap();
        unauth(&call(&st, "GET", &uri, Some(&dt), None).await, &format!("[{n}] actor != act.sub"));
        // stored prefixes
        let mut rec = orig.clone();
        rec.prefixes = Some(json!(["a"]));
        b.store.put_grant(&rec).unwrap();
        unauth(&call(&st, "GET", &uri, Some(&dt), None).await, &format!("[{n}] stored prefixes"));
        b.store.put_grant(&orig).unwrap();
        assert_eq!(call(&st, "GET", &uri, Some(&dt), None).await.status, StatusCode::OK, "[{n}] restored");

        let now = now_unix();
        let mint = |c: Value| crate::auth::mint_hs256(&c, SECRET);
        let aud = crate::auth::DELEGATED_AUD;
        let cases: Vec<(&str, String)> = vec![
            ("unknown grant", forge(&alice, &bob, "no-such-grant")),
            (
                "token exp in the past",
                mint(
                    json!({"sub": alice, "aud": aud, "act": {"sub": bob}, "grant": g, "iat": now - 100, "exp": now - 10}),
                ),
            ),
            ("no act", mint(json!({"sub": alice, "aud": aud, "grant": g, "iat": now, "exp": now + 600}))),
            ("no grant", mint(json!({"sub": alice, "aud": aud, "act": {"sub": bob}, "iat": now, "exp": now + 600}))),
            (
                "act is a string",
                mint(json!({"sub": alice, "aud": aud, "act": bob, "grant": g, "iat": now, "exp": now + 600})),
            ),
            (
                "array aud",
                mint(
                    json!({"sub": alice, "aud": ["x", aud], "act": {"sub": carol}, "grant": g, "iat": now, "exp": now + 600}),
                ),
            ),
            (
                "another key",
                crate::auth::mint_hs256(
                    &json!({"sub": alice, "aud": aud, "act": {"sub": bob}, "grant": g, "iat": now, "exp": now + 600}),
                    b"some-other-key",
                ),
            ),
        ];
        for (label, t) in cases {
            unauth(&call(&st, "GET", &uri, Some(&t), None).await, &format!("[{n}] {label}"));
        }
    }
}

/// D4 "Recognition": an `act` / `grant` claim on a credential the server did not
/// issue through D3 (no `aud` of `restact-delegated`) is IGNORED: the token is an
/// ordinary bearer for `sub`, carries no bound, and the claims are not matchable.
/// Kills: recognition by `act` rather than by `aud`.
async fn d4_an_act_claim_on_any_other_credential_is_ignored() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let (g, _dt) = deleg(&st, &token(&alice), &bob, ro()).await; // a live RO grant exists
        let t = token_with(&alice, json!({"act": {"sub": bob}, "grant": g, "aud": "something-else"}));
        let obj = uniq("ws");
        // An ordinary bearer: a write is fine (it would be `delegation-bound` under the RO grant).
        let r = call(&st, "PUT", &format!("/act/{obj}"), Some(&t), Some(json!({"k": "v"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        // D4: an `act` claim on any other credential is "not matchable", whatever
        // its shape. A STRING `act` would be flattened to `claim:act=` by the scalar
        // claim flattening; the `dept` claim on the same token proves the matcher
        // path works (control).
        let dave = uniq("dave");
        let by_act = readable_by(&st, &token(&dave), &[&format!("claim:act={bob}")]).await;
        let by_dept = readable_by(&st, &token(&dave), &["claim:dept=eng"]).await;
        let s = token_with(&alice, json!({"act": bob, "dept": "eng"}));
        assert_eq!(
            call(&st, "GET", &format!("/act/{by_dept}"), Some(&s), None).await.status,
            StatusCode::OK,
            "[{n}] control: a scalar claim matches"
        );
        denied_by_policy(
            &call(&st, "GET", &format!("/act/{by_act}"), Some(&s), None).await,
            &format!("[{n}] claim:act= must match nothing"),
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn d4_a_grant_without_mismatch_claim_cases() {
    crate::tests::test_support::run_async_cases!(
        d4_a_grant_with_no_recorded_exchange_is_401,
        d4_restore_without_the_exchange_refuses_a_previously_good_token,
        d4_each_mismatch_and_malformed_shape_is_401,
        d4_an_act_claim_on_any_other_credential_is_ignored,
    );
}

// =========================================================================
// D5 - the ceiling, the snapshot, the actor adds nothing
// =========================================================================

/// DELEG-CEILING. Ordinary authorization is evaluated for the delegated
/// principal. (1) An object only bob may read is refused through alice's grant to
/// bob: the actor adds nothing, and a matcher naming the actor does not admit.
/// (2) Alice's own object is `200`. (3) Through a grant whose SUBJECT is the
/// groups principal, an object gated on its group is `200`; (4) through alice's
/// grant to the groups principal, the same object is refused: the actor's groups
/// never join the snapshot. Kills: a principal built as the actor, one that unions
/// actor attributes, one that skips the policy check.
async fn deleg_ceiling_the_actor_adds_nothing() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob, dave, grp) = (uniq("alice"), uniq("bob"), uniq("dave"), uniq("grp"));
        let grp_tok = token_with(&grp, json!({"groups": ["eng"]}));

        // (1) only bob (matcher names the actor)
        let bobs = readable_by(&st, &token(&dave), &[&format!("sub:{bob}")]).await;
        assert_eq!(
            call(&st, "GET", &format!("/act/{bobs}"), Some(&token(&bob)), None).await.status,
            StatusCode::OK,
            "[{n}] bob's own bearer reads it"
        );
        let (_g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        denied_by_policy(
            &call(&st, "GET", &format!("/act/{bobs}"), Some(&dt), None).await,
            &format!("[{n}] actor adds nothing"),
        );
        // (2) alice's own
        let alices = mine(&st, &token(&alice)).await;
        assert_eq!(
            call(&st, "GET", &format!("/act/{alices}"), Some(&dt), None).await.status,
            StatusCode::OK,
            "[{n}] subject's own"
        );

        // (3) subject = the groups principal
        let gated = readable_by(&st, &token(&dave), &["group:eng"]).await;
        let (_g, dt_grp) = deleg(&st, &grp_tok, &bob, ro()).await;
        assert_eq!(
            call(&st, "GET", &format!("/act/{gated}"), Some(&dt_grp), None).await.status,
            StatusCode::OK,
            "[{n}] subject's groups apply"
        );
        // (4) actor = the groups principal
        let (_g, dt_a) = deleg(&st, &token(&alice), &grp, ro()).await;
        denied_by_policy(
            &call(&st, "GET", &format!("/act/{gated}"), Some(&dt_a), None).await,
            &format!("[{n}] actor's groups never join"),
        );
    }
}

/// D4 step 3: roles, scopes, groups and claims come from the GRANT'S SNAPSHOT, and
/// the token's own envelope claims (`act`, `grant`, `aud`) are never matchable.
/// Alice's credential carries role `admin`, scope `files:read`, group `eng` and
/// claim `dept=eng`: an object gated on each is `200` through the delegated token
/// and refused for bob's own bearer. Matchers on the envelope (`claim:grant=<id>`,
/// `claim:aud=restact-delegated`) match nothing. Kills: a principal with empty
/// attributes; one read from the token's claims; matchable envelope claims.
async fn d4_the_principal_comes_from_the_snapshot_and_envelope_claims_are_not_matchable() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob, dave) = (uniq("alice"), uniq("bob"), uniq("dave"));
        let at =
            token_with(&alice, json!({"roles": ["admin"], "scope": "files:read", "groups": ["eng"], "dept": "eng"}));
        let (g, dt) = deleg(&st, &at, &bob, ro()).await;
        for m in ["role:admin", "scope:files:read", "group:eng", "claim:dept=eng"] {
            let o = readable_by(&st, &token(&dave), &[m]).await;
            let uri = format!("/act/{o}");
            assert_eq!(
                call(&st, "GET", &uri, Some(&dt), None).await.status,
                StatusCode::OK,
                "[{n}] {m} from the snapshot"
            );
            denied_by_policy(
                &call(&st, "GET", &uri, Some(&token(&bob)), None).await,
                &format!("[{n}] {m} control: bob lacks it"),
            );
        }
        for m in [
            format!("claim:grant={g}"),
            "claim:aud=restact-delegated".to_string(),
            format!("claim:act={bob}"),
            format!("sub:{bob}"),
        ] {
            let o = readable_by(&st, &token(&dave), &[&m]).await;
            denied_by_policy(
                &call(&st, "GET", &format!("/act/{o}"), Some(&dt), None).await,
                &format!("[{n}] {m} must match nothing"),
            );
        }
    }
}

// =========================================================================
// D5 - read-only at every edge
// =========================================================================

/// DELEG-READONLY on the data plane (`enforce_object_scope`, `sub_tokens.rs`). Under a
/// read-only grant: GET, HEAD and `?meta=` facet reads are served; PUT, PATCH,
/// DELETE and POST are `403` `delegation-bound`, including a `$policy` write and
/// a write to a path the subject does not own or that does not exist. The refusal
/// is decided from the request and grant alone, BEFORE policy or existence, so it
/// is no existence oracle: the same code for an absent object, an object of
/// someone else's, and the subject's own. After `PATCH read_only:false` the same
/// token's next PUT succeeds, and after `PATCH read_only:true` it is refused again
/// (the flag is read per request). Kills: the data-plane guard (any method), the
/// guard running after policy/existence, a flag cached in the token.
async fn deleg_readonly_data_plane() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob, dave) = (uniq("alice"), uniq("bob"), uniq("dave"));
        let at = token(&alice);
        let obj = mine(&st, &at).await;
        let theirs = mine(&st, &token(&dave)).await;
        let (g, dt) = deleg(&st, &at, &bob, ro()).await;
        let uri = format!("/act/{obj}");

        // Controls with the subject's own bearer: these are the allowed shapes below.
        for (m, u) in [("GET", uri.clone()), ("HEAD", uri.clone()), ("GET", format!("{uri}?meta=policy"))] {
            assert_eq!(call(&st, m, &u, Some(&at), None).await.status, StatusCode::OK, "[{n}] control {m} {u}");
        }
        assert_eq!(call(&st, "GET", &uri, Some(&dt), None).await.status, StatusCode::OK, "[{n}] GET");
        assert_eq!(call(&st, "HEAD", &uri, Some(&dt), None).await.status, StatusCode::OK, "[{n}] HEAD");
        assert_eq!(
            call(&st, "GET", &format!("{uri}?meta=policy"), Some(&dt), None).await.status,
            StatusCode::OK,
            "[{n}] ?meta= facet read"
        );

        let absent = format!("/act/{}", uniq("absent"));
        for (m, u, body) in [
            ("PUT", uri.clone(), Some(json!({"k": "changed"}))),
            ("PUT", uri.clone(), Some(json!({"k": "v", "$policy": {"read": ["public"]}}))),
            ("PATCH", uri.clone(), Some(json!({"k": "changed"}))),
            ("DELETE", uri.clone(), None),
            ("POST", uri.clone(), Some(json!({}))),
            ("PUT", format!("/act/{theirs}"), Some(json!({"k": "x"}))),
            ("DELETE", format!("/act/{theirs}"), None),
            ("PUT", absent.clone(), Some(json!({"k": "x"}))),
            ("DELETE", absent.clone(), None),
        ] {
            bound(&call(&st, m, &u, Some(&dt), body).await, &format!("[{n}] {m} {u}"));
        }
        let still = call(&st, "GET", &uri, Some(&at), None).await;
        assert_eq!(still.json["k"], json!("v"), "[{n}] nothing changed: {}", still.text);
        assert_eq!(
            call(&st, "GET", &absent, Some(&at), None).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] nothing created"
        );

        // The flag is the stored grant's, read per request.
        let gu = format!("/act/tokens/grants/{g}");
        let patch = |ro: bool| call(&st, "PATCH", &gu, Some(&at), Some(json!({"read_only": ro})));
        assert_eq!(patch(false).await.status, StatusCode::OK, "[{n}] PATCH read_only:false");
        let r = call(&st, "PUT", &uri, Some(&dt), Some(json!({"k": "changed"}))).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] write grant, same token: {}", r.text);
        assert_eq!(call(&st, "GET", &uri, Some(&at), None).await.json["k"], json!("changed"), "[{n}]");
        assert_eq!(patch(true).await.status, StatusCode::OK);
        bound(&call(&st, "PUT", &uri, Some(&dt), Some(json!({"k": "again"}))).await, &format!("[{n}] narrowed again"));
    }
}

/// The ceiling still applies under a WRITE grant: a delegated write to an object
/// the subject cannot write is refused by ordinary policy (not `delegation-bound`),
/// and one the subject can write succeeds. Kills: a bound that is also an
/// allow-widening (a write grant bypassing policy).
async fn deleg_write_grant_is_still_under_the_ceiling() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob, dave) = (uniq("alice"), uniq("bob"), uniq("dave"));
        let (_g, dt) = deleg(&st, &token(&alice), &bob, wr()).await;
        let theirs = mine(&st, &token(&dave)).await;
        // Controls with the subject's own bearer: the same two writes, same outcomes.
        denied_by_policy(
            &call(&st, "PUT", &format!("/act/{theirs}"), Some(&token(&alice)), Some(json!({"k": "x"}))).await,
            &format!("[{n}] control"),
        );
        let o2 = uniq("ws");
        assert_eq!(
            call(&st, "PUT", &format!("/act/{o2}"), Some(&token(&alice)), Some(json!({"k": "x"}))).await.status,
            StatusCode::CREATED,
            "[{n}] control new"
        );
        assert_eq!(
            call(&st, "DELETE", &format!("/act/{o2}"), Some(&token(&alice)), None).await.status,
            StatusCode::NO_CONTENT,
            "[{n}] control delete"
        );
        denied_by_policy(
            &call(&st, "PUT", &format!("/act/{theirs}"), Some(&dt), Some(json!({"k": "x"}))).await,
            &format!("[{n}] dave's object"),
        );
        let obj = uniq("ws");
        assert_eq!(
            call(&st, "PUT", &format!("/act/{obj}"), Some(&dt), Some(json!({"k": "x"}))).await.status,
            StatusCode::CREATED,
            "[{n}] new object"
        );
        assert_eq!(
            call(&st, "DELETE", &format!("/act/{obj}"), Some(&dt), None).await.status,
            StatusCode::NO_CONTENT,
            "[{n}] delete own"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_ceiling_actor_principal_data_grant_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_ceiling_the_actor_adds_nothing,
        d4_the_principal_comes_from_the_snapshot_and_envelope_claims_are_not_matchable,
        deleg_readonly_data_plane,
        deleg_write_grant_is_still_under_the_ceiling,
    );
}

/// The verb arm (`server/dispatch.rs`, `deny_unscoped` site): under a read-only grant a
/// function `GET` is served; an ACTION invocation and every `:verb/<property>`
/// write (code, policy, props, rollback) is `403` `delegation-bound`, even
/// where ordinary policy would answer differently (the native verbs here are owned
/// by `anonymous`, so alice's own write would be a plain `forbidden`: the code
/// proves the bound came first). Under a WRITE grant the action runs. Kills: the
/// verb-arm guard; a guard that refuses function GETs; a guard that ignores the flag.
async fn deleg_readonly_verb_arm() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);
        // Controls: the subject's own bearer runs both natives (so only the bound refuses below).
        assert_eq!(
            call(&st, "GET", "/act/probe:peek", Some(&at), None).await.status,
            StatusCode::OK,
            "[{n}] control peek"
        );
        assert_eq!(
            call(&st, "POST", "/act/probe:poke", Some(&at), Some(json!({}))).await.status,
            StatusCode::OK,
            "[{n}] control poke"
        );
        let (_g, dt) = deleg(&st, &at, &bob, ro()).await;

        let r = call(&st, "GET", "/act/probe:peek", Some(&dt), None).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] function GET: {}", r.text);
        bound(&call(&st, "POST", "/act/probe:poke", Some(&dt), Some(json!({}))).await, &format!("[{n}] action POST"));
        for (m, u) in [
            ("PUT", "/act/probe:poke/code"),
            ("PUT", "/act/probe:poke/policy"),
            ("PUT", "/act/probe:poke/props"),
            ("DELETE", "/act/probe:poke/policy"),
            ("POST", "/act/probe:poke/rollback"),
            ("PUT", "/act/probe:peek/code"),
        ] {
            bound(&call(&st, m, u, Some(&dt), Some(json!({}))).await, &format!("[{n}] {m} {u}"));
        }

        let (_g2, dw) = deleg(&st, &at, &bob, wr()).await;
        let r = call(&st, "POST", "/act/probe:poke", Some(&dw), Some(json!({}))).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] write grant: the action runs: {}", r.text);
    }
}

/// `/operations` (invoke.rs:406/442/482). Reading is allowed (the list; a poll of
/// an absent id answers its ordinary `404`, never the delegation code). Cancelling
/// is a change: `DELETE /operations/{id}` is `403` `delegation-bound` under a
/// read-only grant EVEN FOR AN ABSENT ID (decided before existence), and under a
/// write grant answers the ordinary `404`. Three sites, so three requests: kills
/// each guard separately (a list or poll that wrongly refuses; a cancel that
/// doesn't).
async fn deleg_operations_reads_allowed_cancel_is_a_change() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);
        assert_eq!(call(&st, "GET", "/operations", Some(&at), None).await.status, StatusCode::OK, "[{n}] control list");
        assert_eq!(
            call(&st, "GET", "/operations/op-absent", Some(&at), None).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] control poll"
        );
        assert_eq!(
            call(&st, "DELETE", "/operations/op-absent", Some(&at), None).await.status,
            StatusCode::NOT_FOUND,
            "[{n}] control cancel"
        );
        let (_g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        let r = call(&st, "GET", "/operations", Some(&dt), None).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] list: {}", r.text);
        let r = call(&st, "GET", "/operations/op-absent", Some(&dt), None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] poll of an absent id: {}", r.text);
        assert_ne!(code(&r), "delegation-bound", "[{n}]");
        bound(&call(&st, "DELETE", "/operations/op-absent", Some(&dt), None).await, &format!("[{n}] cancel, RO"));

        let (_g2, dw) = deleg(&st, &token(&alice), &bob, wr()).await;
        let r = call(&st, "DELETE", "/operations/op-absent", Some(&dw), None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] cancel, write grant: ordinary 404: {}", r.text);
        assert_ne!(code(&r), "delegation-bound", "[{n}]");
    }
}

/// Schedules and subscriptions (registrations.rs:287/492/528). Listing is a read.
/// Creating and deleting a registration are changes: `403` `delegation-bound`
/// under a read-only grant, before the body is looked at and before existence. A
/// write grant is NOT refused with the delegation code (PX-5: starting a schedule
/// under a write grant is not refused by the host; the ordinary validation answers).
/// One request per guard: create schedule / create subscription / delete (item).
async fn deleg_registrations_list_allowed_create_and_delete_are_changes() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        for noun in ["schedules", "subscriptions"] {
            let at = token(&alice);
            assert_eq!(
                call(&st, "GET", &format!("/act/{noun}"), Some(&at), None).await.status,
                StatusCode::OK,
                "[{n}] control list {noun}"
            );
            assert_eq!(
                call(&st, "GET", &format!("/act/{noun}/absent"), Some(&at), None).await.status,
                StatusCode::NOT_FOUND,
                "[{n}] control item {noun}"
            );
            assert_eq!(
                call(&st, "DELETE", &format!("/act/{noun}/absent"), Some(&at), None).await.status,
                StatusCode::NOT_FOUND,
                "[{n}] control delete {noun}"
            );
        }
        let (_g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        for noun in ["schedules", "subscriptions"] {
            let r = call(&st, "GET", &format!("/act/{noun}"), Some(&dt), None).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] list {noun}: {}", r.text);
            let r = call(&st, "GET", &format!("/act/{noun}/absent"), Some(&dt), None).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] get an absent {noun} item: {}", r.text);
            assert_ne!(code(&r), "delegation-bound", "[{n}]");
            bound(
                &call(&st, "POST", &format!("/act/{noun}"), Some(&dt), Some(json!({}))).await,
                &format!("[{n}] create {noun}"),
            );
            bound(
                &call(&st, "DELETE", &format!("/act/{noun}/absent"), Some(&dt), None).await,
                &format!("[{n}] delete {noun} item"),
            );
        }
        let (_g2, dw) = deleg(&st, &token(&alice), &bob, wr()).await;
        for noun in ["schedules", "subscriptions"] {
            let r = call(&st, "POST", &format!("/act/{noun}"), Some(&dw), Some(json!({}))).await;
            assert_ne!(code(&r), "delegation-bound", "[{n}] write grant, create {noun}: {}", r.text);
            let r = call(&st, "DELETE", &format!("/act/{noun}/absent"), Some(&dw), None).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] write grant, delete {noun}: {}", r.text);
        }
    }
}

/// `GET /act` (`server/dispatch.rs`): the listing is a READ. A delegated token (read-only or
/// write) lists the SUBJECT's readable objects, and the host does not refuse it
/// (pinned: the sub-token refusal does not extend). Kills: a blanket
/// `deny_unscoped`-style refusal copied onto the listing site.
async fn deleg_the_object_listing_is_a_read() {
    // The first page of the whole store must hold this test's own object.
    for b in crate::tests::grants_tests::backends_own_db().await {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&st, &token(&alice)).await;
        let c = call(&st, "GET", "/act?pageSize=1000", Some(&token(&alice)), None).await;
        assert!(c.status == StatusCode::OK && c.text.contains(&obj), "[{n}] control: {}", c.text);
        for (label, extra) in [("RO", ro()), ("WR", wr())] {
            let (_g, dt) = deleg(&st, &token(&alice), &bob, extra).await;
            let r = call(&st, "GET", "/act?pageSize=1000", Some(&dt), None).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {label}: {}", r.text);
            assert!(r.text.contains(&obj), "[{n}] {label}: the subject's object is listed: {}", r.text);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_readonly_verb_reads_list_object_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_readonly_verb_arm,
        deleg_operations_reads_allowed_cancel_is_a_change,
        deleg_registrations_list_allowed_create_and_delete_are_changes,
        deleg_the_object_listing_is_a_read,
    );
}

// =========================================================================
// D7 - refused surfaces (each: 403 delegation-bound, for a read-only AND a write grant)
// =========================================================================

/// SSE subscribe (the `wants_sse` branch of the data plane). A `GET` with
/// `Accept: text/event-stream` is a read the read-only rule would admit, so only the
/// SSE refusal stops it: `403` `delegation-bound` under both kinds of grant, and no
/// stream is opened. Control: the subject's own bearer opens the stream (`200`).
/// Kills: the SSE guard. (Reads status only: an open stream never ends.)
async fn d7_sse_subscribe_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let obj = mine(&st, &token(&alice)).await;
        let uri = format!("/act/{obj}");
        let sse = |tok: String| {
            let (st, uri) = (st.clone(), uri.clone());
            async move {
                let req = Request::builder()
                    .method("GET")
                    .uri(&uri)
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .header(header::ACCEPT, "text/event-stream")
                    .body(Body::empty())
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(10), crate::grants::test_router(&st).oneshot(req))
                    .await
                    .expect("headers within 10 s")
                    .expect("response")
            }
        };
        let c = sse(token(&alice)).await;
        assert_eq!(c.status(), StatusCode::OK, "[{n}] control: the subject's own bearer opens the stream");
        assert!(
            c.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .starts_with("text/event-stream"),
            "[{n}] control is a real stream"
        );
        drop(c);
        for (label, extra) in [("RO", ro()), ("WR", wr())] {
            let (_g, dt) = deleg(&st, &token(&alice), &bob, extra).await;
            let req = Request::builder()
                .method("GET")
                .uri(&uri)
                .header(header::AUTHORIZATION, format!("Bearer {dt}"))
                .header(header::ACCEPT, "text/event-stream")
                .body(Body::empty())
                .unwrap();
            let resp = tokio::time::timeout(Duration::from_secs(10), crate::grants::test_router(&st).oneshot(req))
                .await
                .expect("headers within 10 s")
                .expect("response");
            let status = resp.status();
            if status == StatusCode::FORBIDDEN {
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                assert_eq!(v["restact_code"], json!("delegation-bound"), "[{n}] {label}: {v}");
            } else {
                panic!("[{n}] {label}: SSE under delegation must be 403 delegation-bound, got {status}");
            }
        }
    }
}

/// The remote MCP facet admits a delegated token (ADR-0188). `list_verbs` under a
/// read-only or a write grant is a normal result, equal to the subject's own bearer's:
/// a delegated token sees the subject's view. Kills: a facet that refuses the surface.
async fn d7_mcp_facet_admits_a_delegated_token_with_the_subjects_view() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { mcp: true, ..Cfg::default() });
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let mcp = |tok: String| {
            let st = st.clone();
            async move {
                let req = Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::HOST, "localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json, text/event-stream")
                    .header("mcp-protocol-version", "2025-11-25")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::from(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_verbs", "arguments": {}}}).to_string()))
                    .unwrap();
                raw(crate::grants::test_router(&st), req).await
            }
        };
        let c = mcp(token(&alice)).await;
        assert_eq!(c.json["result"]["isError"], json!(false), "[{n}] control: {}", c.text);
        for (label, extra) in [("RO", ro()), ("WR", wr())] {
            let (_g, dt) = deleg(&st, &token(&alice), &bob, extra).await;
            let r = mcp(dt).await;
            assert_eq!(r.json["result"]["isError"], json!(false), "[{n}] {label}: {}", r.text);
            assert_eq!(r.json["result"], c.json["result"], "[{n}] {label}: the subject's own view");
        }
    }
}

/// One `tools/call` through the delegation-recognising router; the JSON-RPC answer.
async fn mcp_tool(st: &Arc<AppState>, tok: &str, tool: &str, args: Value) -> Resp {
    mcp_rpc(
        st,
        tok,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}),
    )
    .await
}

async fn mcp_rpc(st: &Arc<AppState>, tok: &str, body: Value) -> Resp {
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    raw(crate::grants::test_router(st), req).await
}

/// The tool result's problem or body: `structuredContent`.
fn structured(r: &Resp) -> &Value {
    &r.json["result"]["structuredContent"]
}

/// A read-only delegated token reads through the facet as it does over HTTP (ADR-0188 D2, D4,
/// D5, D6): `get_object`, `list_objects` and a function through `call_function` are admitted
/// and answer what the HTTP read answers. Kills: a facet that still refuses the surface.
async fn mcp_facet_read_only_token_reads_as_http_does() {
    // Two listings of the whole store are compared, so no other test may write between them.
    for b in crate::tests::grants_tests::backends_own_db().await {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { mcp: true, ..Cfg::default() });
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);
        let obj = mine(&st, &at).await;
        let (_g, dt) = deleg(&st, &at, &bob, ro()).await;

        let http = call(&st, "GET", &format!("/act/{obj}"), Some(&dt), None).await;
        assert_eq!(http.status, StatusCode::OK, "[{n}] control: the HTTP read: {}", http.text);
        let r = mcp_tool(&st, &dt, "get_object", json!({"path": obj})).await;
        assert_eq!(r.json["result"]["isError"], json!(false), "[{n}] get_object: {}", r.text);
        assert_eq!(structured(&r), &http.json, "[{n}] get_object answers what GET answers");

        let http = call(&st, "GET", "/act", Some(&dt), None).await;
        assert_eq!(http.status, StatusCode::OK, "[{n}] control: the HTTP listing: {}", http.text);
        let r = mcp_tool(&st, &dt, "list_objects", json!({})).await;
        assert_eq!(r.json["result"]["isError"], json!(false), "[{n}] list_objects: {}", r.text);
        assert!(r.text.contains(&obj), "[{n}] non-vacuity: the listing names the subject's object {obj}: {}", r.text);
        assert_eq!(structured(&r), &http.json, "[{n}] list_objects answers the page GET /act answers");

        // The delegated credential is never handed to a native verb, as on the HTTP plane; the
        // subject's own bearer through the facet is (so the probe can tell the two apart).
        let (_gw, wt) = deleg(&st, &at, &bob, wr()).await;
        for (who, tok, route) in
            [("read-only", &dt, "probe:peek"), ("write", &wt, "probe:peek"), ("write", &wt, "probe:peekact")]
        {
            let tool = if route == "probe:peek" { "call_function" } else { "call_action" };
            let r = mcp_tool(&st, tok, tool, json!({"route": route})).await;
            assert_eq!(r.json["result"]["isError"], json!(false), "[{n}] {who} grant, {route}: {}", r.text);
            assert_eq!(
                structured(&r)["auth"],
                json!(false),
                "[{n}] the facet withholds the delegated Authorization header from {route} ({who} grant): {}",
                r.text
            );
        }
        let r = mcp_tool(&st, &at, "call_function", json!({"route": "probe:peek"})).await;
        assert_eq!(
            structured(&r)["auth"],
            json!(true),
            "[{n}] control: the subject's own bearer reaches the native verb: {}",
            r.text
        );
    }
}

/// A read-only token invoking an ACTION through the facet is the HTTP POST's refusal, as the
/// same JSON problem (ADR-0188 D3); a write grant runs it. A private action of another
/// principal answers `delegation-bound` too, not `forbidden`, because the check precedes the
/// policy; an undeployed route answers the 404 the subject's own token gets, before the grant is
/// looked at. Kills: a facet that skips `deny_change`, or runs it after policy or resolution.
async fn mcp_facet_read_only_token_cannot_invoke_an_action() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { mcp: true, ..Cfg::default() });
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);
        let (_g, dt) = deleg(&st, &at, &bob, ro()).await;
        let (_gw, wt) = deleg(&st, &at, &bob, wr()).await;

        for route in ["probe:poke", "carols:poke"] {
            let http = call(&st, "POST", &format!("/act/{route}"), Some(&dt), Some(json!({}))).await;
            bound(&http, &format!("[{n}] control: the HTTP POST of {route}"));
            let r = mcp_tool(&st, &dt, "call_action", json!({"route": route})).await;
            assert_eq!(r.json["result"]["isError"], json!(true), "[{n}] {route}: {}", r.text);
            assert_eq!(structured(&r)["restact_code"], json!("delegation-bound"), "[{n}] {route}: {}", r.text);
            assert_eq!(structured(&r), &http.json, "[{n}] {route}: the facet's problem is the HTTP POST's");
        }

        // Control: the private action is refused by policy for alice's own bearer, so the
        // delegation-bound above is the ordering and not the policy.
        let own = mcp_tool(&st, &at, "call_action", json!({"route": "carols:poke"})).await;
        assert_eq!(structured(&own)["restact_code"], json!("forbidden"), "[{n}] control: {}", own.text);

        // A write grant runs the public action, as over HTTP.
        let r = mcp_tool(&st, &wt, "call_action", json!({"route": "probe:poke"})).await;
        assert_eq!(r.json["result"]["isError"], json!(false), "[{n}] a write grant runs the action: {}", r.text);
        assert_eq!(structured(&r), &json!({"poked": true}), "[{n}]");

        // An undeployed route: the subject's own 404, before the grant is looked at.
        let own = mcp_tool(&st, &at, "call_action", json!({"route": "nowhere:poke"})).await;
        assert_eq!(own.json["result"]["isError"], json!(true), "[{n}] control: {}", own.text);
        assert_ne!(structured(&own)["restact_code"], json!("delegation-bound"), "[{n}] control: {}", own.text);
        let r = mcp_tool(&st, &dt, "call_action", json!({"route": "nowhere:poke"})).await;
        assert_eq!(
            structured(&r),
            structured(&own),
            "[{n}] an undeployed route answers as the subject's own token does: {}",
            r.text
        );
    }
}

/// The wrong-kind refusal comes before the grant and the policy, so it is `405` under either grant.
/// An action called with `call_action` under a read-only grant stays `delegation-bound`.
async fn mcp_facet_wrong_kind_is_refused_before_the_delegation_check() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { mcp: true, ..Cfg::default() });
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);
        let (_g, dt) = deleg(&st, &at, &bob, ro()).await;
        let (_gw, wt) = deleg(&st, &at, &bob, wr()).await;
        for (who, tok) in [("own", &at), ("read-only", &dt), ("write", &wt)] {
            for (tool, route, other) in [
                ("call_function", "probe:poke", "call_action"),
                ("call_function", "carols:poke", "call_action"),
                ("call_action", "probe:peek", "call_function"),
            ] {
                let r = mcp_tool(&st, tok, tool, json!({"route": route})).await;
                assert_eq!(structured(&r)["restact_code"], json!("method-not-allowed"), "[{n}] {who}: {}", r.text);
                assert_eq!(structured(&r)["status"], json!(405), "[{n}] {who} {tool} {route}: {}", r.text);
                let detail = structured(&r)["detail"].as_str().unwrap_or_default();
                assert!(detail.contains(other), "[{n}] {who}: the detail names {other}: {}", r.text);
                assert!(structured(&r).get("poked").is_none(), "[{n}] the handler did not run: {}", r.text);
            }
        }
        let r = mcp_tool(&st, &dt, "call_action", json!({"route": "probe:poke"})).await;
        assert_eq!(structured(&r)["restact_code"], json!("delegation-bound"), "[{n}] {}", r.text);
    }
}

/// `get_operation` answers a delegated token what `GET /operations/{id}` answers it, for its
/// subject's operation, another principal's and an unknown one.
async fn mcp_facet_get_operation_answers_a_delegated_token_as_the_get_does() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { mcp: true, ..Cfg::default() });
        let (alice, bob, carol) = (uniq("alice"), uniq("bob"), uniq("carol"));
        let at = token(&alice);
        let (_g, dt) = deleg(&st, &at, &bob, ro()).await;
        let (_gw, wt) = deleg(&st, &at, &bob, wr()).await;
        let mut names = Vec::new();
        for owner in [&at, &token(&carol)] {
            let s =
                send_h(&st, "POST", "/act/probe:poke", Some(owner), &[("prefer", "respond-async")], Some(json!({})))
                    .await;
            assert_eq!(s.status, StatusCode::ACCEPTED, "[{n}] control: {}", s.text);
            let name = s.json["name"].as_str().expect("name").to_string();
            for _ in 0..500 {
                let p = call(&st, "GET", &format!("/{name}"), Some(owner), None).await;
                if p.json["done"] == json!(true) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            names.push(name);
        }
        names.push("operations/op-absent".to_string());
        for (who, tok) in [("read-only", &dt), ("write", &wt)] {
            for (i, name) in names.iter().enumerate() {
                let http = call(&st, "GET", &format!("/{name}"), Some(tok), None).await;
                let want = if i == 0 { StatusCode::OK } else { StatusCode::NOT_FOUND };
                assert_eq!(http.status, want, "[{n}] control: {who} GET {name}: {}", http.text);
                let r = mcp_tool(&st, tok, "get_operation", json!({"name": name})).await;
                assert_eq!(r.json["result"]["isError"], json!(i != 0), "[{n}] {who} {name}: {}", r.text);
                assert_eq!(structured(&r), &http.json, "[{n}] {who} {name}: the facet answers as the GET does");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn d7_sse_subscribe_facet_read_token_cases() {
    crate::tests::test_support::run_async_cases!(
        d7_sse_subscribe_is_refused,
        d7_mcp_facet_admits_a_delegated_token_with_the_subjects_view,
        mcp_facet_read_only_token_reads_as_http_does,
        mcp_facet_read_only_token_cannot_invoke_an_action,
        mcp_facet_wrong_kind_is_refused_before_the_delegation_check,
        mcp_facet_get_operation_answers_a_delegated_token_as_the_get_does,
    );
}

/// Every facet tool is classified as a read or an invocation (ADR-0188 D9). The names come from
/// the real `tools/list`, so a new tool fails here until it is classified in this table, and a
/// read-only delegated token is then held to the class: a read is admitted, an invocation of an
/// action is refused `delegation-bound`.
async fn mcp_facet_every_tool_is_classified_for_a_read_only_token() {
    enum Class {
        Read(Value),
        Invocation(Value),
    }
    let st0 = build(backends()[0].store.clone(), Cfg { mcp: true, ..Cfg::default() });
    let (alice, bob) = (uniq("alice"), uniq("bob"));
    let at = token(&alice);
    let obj = mine(&st0, &at).await;
    let (_g, dt) = deleg(&st0, &at, &bob, ro()).await;
    let started =
        send_h(&st0, "POST", "/act/probe:poke", Some(&at), &[("prefer", "respond-async")], Some(json!({}))).await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "control: an operation of alice's: {}", started.text);
    let op = started.json["name"].as_str().expect("operation name").to_string();
    let classified = |name: &str| -> Option<Class> {
        match name {
            "list_verbs" | "list_objects" => Some(Class::Read(json!({}))),
            "get_object" => Some(Class::Read(json!({"path": obj}))),
            "get_operation" => Some(Class::Read(json!({"name": op}))),
            "call_function" => Some(Class::Read(json!({"route": "probe:peek"}))),
            "call_action" => Some(Class::Invocation(json!({"route": "probe:poke"}))),
            _ => None,
        }
    };
    let listed = mcp_rpc(&st0, &at, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await;
    let tools: Vec<String> = listed.json["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list: {}", listed.text))
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();
    assert_eq!(tools.len(), 6, "the facet lists six tools: {}", listed.text);
    for tool in &tools {
        let Some(class) = classified(tool) else {
            panic!("facet tool {tool:?} is unclassified: decide whether a read-only delegated token may call it, then add it to this table and to the facet's own classification");
        };
        match class {
            Class::Read(args) => {
                let r = mcp_tool(&st0, &dt, tool, args).await;
                assert_eq!(
                    r.json["result"]["isError"],
                    json!(false),
                    "{tool} is a read and a read-only token is admitted: {}",
                    r.text
                );
            }
            Class::Invocation(args) => {
                let r = mcp_tool(&st0, &dt, tool, args).await;
                assert_eq!(
                    structured(&r)["restact_code"],
                    json!("delegation-bound"),
                    "{tool} is an invocation of an action and a read-only token is refused: {}",
                    r.text
                );
            }
        }
    }
}

/// A sub-token stays refused `forbidden` at the facet on a delegation-recognising router, for
/// all six tools (ADR-0188 D1: only the delegated-aud refusal is lifted).
async fn mcp_facet_sub_token_stays_refused_with_delegation_live() {
    let b = &backends()[0];
    let st = build(b.store.clone(), Cfg { mcp: true, ..Cfg::default() });
    let now = now_unix();
    let sub = crate::auth::mint_hs256(
        &json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "", "read_only": true, "iat": now, "exp": now + 300}),
        SECRET,
    );
    for (tool, args) in [
        ("list_verbs", json!({})),
        ("list_objects", json!({})),
        ("get_object", json!({"path": "doc"})),
        ("call_function", json!({"route": "probe:peek"})),
        ("call_action", json!({"route": "probe:poke"})),
        ("get_operation", json!({"name": "operations/op-1"})),
    ] {
        let r = mcp_tool(&st, &sub, tool, args).await;
        assert_eq!(r.json["result"]["isError"], json!(true), "{tool}: {}", r.text);
        assert_eq!(structured(&r)["restact_code"], json!("forbidden"), "{tool}: {}", r.text);
    }
}

/// M8 on the MCP facet: on a router that does not recognise delegation (dark), a delegated
/// token is an ordinary authentication failure, the HTTP `401` with `unauthorized`, never D7's
/// `delegation-bound`: that router knows no delegated tokens. Kills: a facet that
/// recognises delegation whatever its router does.
async fn m8_mcp_facet_follows_its_routers_recognition() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { mcp: true, ..Cfg::default() });
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let (_g, dt) = deleg(&st, &token(&alice), &bob, wr()).await;
        let req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .header(header::AUTHORIZATION, format!("Bearer {dt}"))
            .body(Body::from(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_verbs", "arguments": {}}}).to_string()))
            .unwrap();
        let r = raw(crate::build_router_assembled(st.clone(), Vec::new(), false), req).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] {}", r.text);
        assert!(r.headers.contains_key(header::WWW_AUTHENTICATE), "[{n}] {:?}", r.headers);
        assert_eq!(
            r.json["restact_code"],
            json!("unauthorized"),
            "[{n}] a dark router knows no delegated tokens: {}",
            r.text
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_facet_every_token_follows_cases() {
    crate::tests::test_support::run_async_cases!(
        mcp_facet_every_tool_is_classified_for_a_read_only_token,
        mcp_facet_sub_token_stays_refused_with_delegation_live,
        m8_mcp_facet_follows_its_routers_recognition,
    );
}

/// Embedder custom routes (`custom_routes.rs`). The handler never runs under a delegated
/// token (read-only or write grant): `403` `delegation-bound`. Control: the subject's
/// own bearer reaches it. Kills: the custom-route guard.
async fn d7_embedder_custom_routes_are_refused() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let mut hb = crate::HostBuilder::new().register_route(
            "GET",
            "/probe/custom",
            Arc::new(move |_rc: crate::RouteContext| {
                h.fetch_add(1, Ordering::SeqCst);
                Ok(crate::RouteResponse::json(b"{\"ok\":true}".to_vec()))
            }),
        );
        let routes = hb.take_routes();
        let router = || crate::build_router_assembled(st.clone(), routes.clone(), true);
        let get = |tok: String| {
            let router = router();
            async move {
                let req = Request::builder()
                    .method("GET")
                    .uri("/probe/custom")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::empty())
                    .unwrap();
                raw(router, req).await
            }
        };
        let c = get(token(&alice)).await;
        assert_eq!(c.status, StatusCode::OK, "[{n}] control: {}", c.text);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        for (label, extra) in [("RO", ro()), ("WR", wr())] {
            let (_g, dt) = deleg(&st, &token(&alice), &bob, extra).await;
            bound(&get(dt).await, &format!("[{n}] {label} custom route"));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1, "[{n}] the handler never ran under delegation");
        // A delegated token whose authentication FAILS (revoked here; lapsed and
        // never-exchanged alike) is refused too, never run as anonymous.
        let (gid, dt) = deleg(&st, &token(&alice), &bob, wr()).await;
        assert_eq!(
            call(&st, "DELETE", &format!("/act/tokens/grants/{gid}"), Some(&token(&alice)), None).await.status,
            StatusCode::NO_CONTENT,
            "[{n}] revoke"
        );
        bound(&get(dt).await, &format!("[{n}] revoked delegated token on a custom route"));
        let forged = forge(&alice, &bob, "no-such-grant");
        bound(&get(forged).await, &format!("[{n}] unknown-grant delegated token on a custom route"));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "[{n}] the handler never ran for a failing delegated token");
        // An ordinary token that fails authentication is a plain 401, as on /act.
        let c = get("not-a-token".to_string()).await;
        assert_eq!(c.status, StatusCode::UNAUTHORIZED, "[{n}] an invalid ordinary bearer is 401: {}", c.text);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "[{n}] the handler never ran for an invalid bearer");
    }
}

/// `/admin/reset` (admin.rs:65). Admitted-by-policy (`public`) for any caller, so
/// only the delegation refusal stops a delegated token: `403` `delegation-bound`,
/// and NOTHING is wiped (the grant is still stored). Kills: the admin-reset guard.
async fn d7_admin_reset_is_refused() {
    // The control wipes the store, which on PostgreSQL is every row of the database, so it
    // must not be the one other tests share.
    for b in crate::tests::grants_tests::backends_own_db().await {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { reset: true, ..Cfg::default() });
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        // Control first (it wipes the store): the policy admits the subject's own bearer.
        let c = call(&st, "POST", "/admin/reset", Some(&token(&alice)), Some(json!({}))).await;
        assert_eq!(c.status, StatusCode::OK, "[{n}] control: {}", c.text);
        for (label, extra) in [("RO", ro()), ("WR", wr())] {
            let (g, dt) = deleg(&st, &token(&alice), &bob, extra).await;
            bound(
                &call(&st, "POST", "/admin/reset", Some(&dt), Some(json!({}))).await,
                &format!("[{n}] {label} reset"),
            );
            assert!(stored(&b.store, &g).is_some(), "[{n}] {label}: nothing was wiped");
        }
    }
}

/// `/admin/reown` (admin_reown.rs; ADR-0111 D8 item 6). Admitted-by-policy (`public`)
/// for any caller, so only the delegation refusal stops a delegated token: `403`
/// `delegation-bound`, before the body is even parsed (an empty body is also
/// refused as `delegation-bound`, not `400`). Kills: the admin-reown guard.
async fn d7_admin_reown_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { reown: true, ..Cfg::default() });
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let body = json!({"from": alice, "to": bob, "path": uniq("rw"), "dryRun": true});
        let c = call(&st, "POST", "/admin/reown", Some(&token(&alice)), Some(body.clone())).await;
        assert_eq!(c.status, StatusCode::OK, "[{n}] control: the policy admits the bearer: {}", c.text);
        for (label, extra) in [("RO", ro()), ("WR", wr())] {
            let (_g, dt) = deleg(&st, &token(&alice), &bob, extra).await;
            bound(
                &call(&st, "POST", "/admin/reown", Some(&dt), Some(body.clone())).await,
                &format!("[{n}] {label} reown"),
            );
            bound(
                &call(&st, "POST", "/admin/reown", Some(&dt), Some(json!({}))).await,
                &format!("[{n}] {label} reown, empty body"),
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn d7_embedder_custom_reset_reown_cases() {
    crate::tests::test_support::run_async_cases!(
        d7_embedder_custom_routes_are_refused,
        d7_admin_reset_is_refused,
        d7_admin_reown_is_refused,
    );
}

/// `/admin/checkpoint` (checkpoint.rs:201). As above, with its own policy. Kills:
/// the admin-checkpoint guard.
async fn d7_admin_checkpoint_is_refused() {
    for b in backends() {
        let n = b.name;
        let dir = tempfile::tempdir().expect("tempdir");
        let st = build(b.store.clone(), Cfg { checkpoint: Some(dir.path().to_path_buf()), ..Cfg::default() });
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let c = call(&st, "POST", "/admin/checkpoint", Some(&token(&alice)), Some(json!({}))).await;
        // PostgreSQL has no host checkpoint (the backend's own tooling is the
        // way): its control is the ordinary 500 "not supported" AFTER the policy
        // admitted the caller, so the control still proves the route is reached.
        let pg = n == "postgres";
        if pg {
            assert_eq!(c.status, StatusCode::INTERNAL_SERVER_ERROR, "[{n}] control: {}", c.text);
            assert!(c.text.contains("not supported for the postgresql backend"), "[{n}] control: {}", c.text);
        } else {
            assert_eq!(
                c.status,
                StatusCode::OK,
                "[{n}] control: the policy admits the subject's own bearer: {}",
                c.text
            );
        }
        let baseline = std::fs::read_dir(dir.path()).map(|d| d.count()).unwrap_or(0);
        assert!(pg || baseline > 0, "[{n}] control wrote a snapshot");
        for (label, extra) in [("RO", ro()), ("WR", wr())] {
            let (_g, dt) = deleg(&st, &token(&alice), &bob, extra).await;
            bound(
                &call(&st, "POST", "/admin/checkpoint", Some(&dt), Some(json!({}))).await,
                &format!("[{n}] {label} checkpoint"),
            );
        }
        let entries = std::fs::read_dir(dir.path()).map(|d| d.count()).unwrap_or(0);
        assert_eq!(entries, baseline, "[{n}] no further snapshot was taken");
    }
}

/// D7 PX-3 / DELEG-NO-REDELEGATION: a delegated principal is refused `403`
/// `delegation-bound` on every method of the grants API and on sub-token minting,
/// read-only or write grant. Nothing changes (the grant it holds stays). One
/// request per handler, so each handler's guard is killed separately. Kills: the
/// grants handlers' D7 refusal; sub_tokens.rs:240's.
#[tokio::test(flavor = "multi_thread")]
async fn d7_a_delegated_token_cannot_reach_the_grants_api_or_mint() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob, carol) = (uniq("alice"), uniq("bob"), uniq("carol"));
        let obj = mine(&st, &token(&alice)).await;
        for (label, extra) in [("RO", ro()), ("WR", wr())] {
            let (g, dt) = deleg(&st, &token(&alice), &bob, extra).await;
            let item = format!("/act/tokens/grants/{g}");
            for (m, u, body) in [
                ("POST", "/act/tokens/grants".to_string(), Some(json!({"actor": carol}))),
                ("GET", "/act/tokens/grants".to_string(), None),
                ("GET", item.clone(), None),
                ("PATCH", item.clone(), Some(json!({"read_only": false}))),
                ("DELETE", item.clone(), None),
                ("POST", "/act/tokens/sub".to_string(), Some(json!({"prefix": obj}))),
            ] {
                bound(&call(&st, m, &u, Some(&dt), body).await, &format!("[{n}] {label} {m} {u}"));
            }
            let g = stored(&b.store, &g).expect("the grant survives");
            assert_eq!(g.read_only, label == "RO", "[{n}] {label}: PATCH did not apply");
        }
    }
}

// =========================================================================
// D13 - secret values stay the user's to type
// =========================================================================

/// DELEG-SECRET-VALUE. On a `secrets-management` server, under a WRITE grant (so
/// the read-only rule is out of the way): a delegated write that
/// names a value is `403` `delegation-bound` and never reaches the backend; creating
/// the secret without a value is allowed (`201`). Control: the
/// subject's own bearer writes the value and the backend is hit once.
/// Kills: the D13 guard; a guard that refuses every delegated write of a secret.
async fn d13_a_delegated_value_put_is_refused_but_a_secret_without_one_may_be_created() {
    for b in backends() {
        let n = b.name;
        let sb = Arc::new(Vault::default());
        let st = build(b.store.clone(), Cfg { secrets: Some(sb.clone()), ..Cfg::default() });
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let (_g, dt) = deleg(&st, &token(&alice), &bob, wr()).await;
        let secret = format!("ws/{}/stripe-key", uniq("w"));

        // Control first: the user's own bearer types the value; the backend is hit once.
        let own = format!("ws/{}/own-key", uniq("w"));
        let (status, text) = put_secret(&st, Some(&token(&alice)), &own, "typed-by-the-user").await;
        assert!(status.is_success(), "[{n}] control: {status} {text}");
        assert_eq!(sb.calls("put"), 1, "[{n}] control reached the backend");
        let meta_only = format!("/secrets/ws/{}/meta-only", uniq("w"));
        let r = call(&st, "PUT", &meta_only, Some(&token(&alice)), Some(json!({}))).await;
        assert_eq!(
            r.status,
            StatusCode::CREATED,
            "[{n}] control: a create without a value is an ordinary write: {}",
            r.text
        );

        let (status, text) = put_secret(&st, Some(&dt), &secret, "sk_live_PLANTED").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "[{n}] delegated value write: {text}");
        assert!(text.contains("\"delegation-bound\""), "[{n}] delegated value write: {text}");
        assert!(!text.contains("sk_live_PLANTED"), "[{n}] the value is never echoed");
        assert_eq!(sb.calls("put"), 1, "[{n}] the backend never saw the value");
        let key = crate::wasm_exec::secret_records::record_key(&secret);
        assert!(st.store.get_attrs(&key).expect("record").is_empty(), "[{n}] the refused write stored a record");

        let r = call(&st, "PUT", &format!("/secrets/{secret}"), Some(&dt), Some(json!({}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] creating the secret without a value is allowed: {}", r.text);
        assert_eq!(sb.calls("put"), 1, "[{n}]");
    }
}

/// A read-only grant reads its subject's secret and neither changes, deletes nor creates one.
async fn d7_a_read_only_grant_changes_no_secret() {
    for b in backends() {
        let n = b.name;
        let sb = Arc::new(Vault::default());
        let st = build(b.store.clone(), Cfg { secrets: Some(sb.clone()), ..Cfg::default() });
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let (_g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        let (held, free) = (format!("ws/{}/held", uniq("w")), format!("ws/{}/free", uniq("w")));
        let (status, text) = put_secret(&st, Some(&token(&alice)), &held, "typed-by-the-user").await;
        assert!(status.is_success(), "[{n}] control: {status} {text}");
        let record =
            |name: &str| st.store.get_attrs(&crate::wasm_exec::secret_records::record_key(name)).expect("record");
        let before = record(&held);

        let r = call(&st, "GET", &format!("/secrets/{held}"), Some(&dt), None).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control: it reads: {}", r.text);
        for (method, name, body) in [
            ("PUT", &held, Some(json!({"connectors": []}))),
            ("PUT", &free, Some(json!({}))),
            ("DELETE", &held, None),
            ("DELETE", &free, None),
        ] {
            let r = call(&st, method, &format!("/secrets/{name}"), Some(&dt), body).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {method} {name}: {}", r.text);
            assert!(r.text.contains("\"delegation-bound\""), "[{n}] {method} {name}: {}", r.text);
        }
        assert_eq!(record(&held), before, "[{n}] the record is as it was");
        assert!(record(&free).is_empty(), "[{n}] nothing was created");
        assert_eq!((sb.calls("put"), sb.calls("delete")), (1, 0), "[{n}] the backend was not asked");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn d7_admin_checkpoint_delegated_value_cases() {
    crate::tests::test_support::run_async_cases!(
        d7_admin_checkpoint_is_refused,
        d13_a_delegated_value_put_is_refused_but_a_secret_without_one_may_be_created,
        d7_a_read_only_grant_changes_no_secret,
    );
}

// =========================================================================
// D7 - native verbs: NativeCtx::header withholds Authorization
// =========================================================================

/// `NativeCtx::header` (wasm_exec/native.rs ~138). A native function reports whether
/// `ctx.header("authorization")` is present: under the subject's ordinary bearer it
/// is (control: the harness does deliver the header), under a delegated token
/// (read-only or write grant) it is NOT, in any letter case. Kills: the header
/// filter; a filter that withholds it for everyone.
async fn d7_native_header_withholds_authorization_under_delegation() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let r = call(&st, "GET", "/act/probe:peek", Some(&token(&alice)), None).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control: {}", r.text);
        assert_eq!(
            r.json["auth"],
            json!(true),
            "[{n}] control: an ordinary bearer's header reaches a native verb: {}",
            r.text
        );
        for (label, extra) in [("RO", ro()), ("WR", wr())] {
            let (_g, dt) = deleg(&st, &token(&alice), &bob, extra).await;
            let r = call(&st, "GET", "/act/probe:peek", Some(&dt), None).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {label}: {}", r.text);
            assert_eq!(
                r.json["auth"],
                json!(false),
                "[{n}] {label}: a native verb is never handed the raw delegated bearer: {}",
                r.text
            );
            assert!(!r.text.contains(&dt), "[{n}] {label}");
        }
        // The other three call sites of the header filter (D7 holds on every path
        // a native verb is reached by): a verb-arm ACTION, and the accessor
        // FUNCTION and ACTION. Controls first (the ordinary bearer's header is
        // delivered on each), then the write grant (a read-only grant refuses the
        // two actions before they run).
        let paths: [(&str, &str, Option<Value>); 3] = [
            ("POST", "/act/probe:peekact", Some(json!({}))),
            ("GET", "/act/acc", None),
            ("PUT", "/act/acc", Some(json!({}))),
        ];
        let (_g, dw) = deleg(&st, &token(&alice), &bob, wr()).await;
        for (m, uri, body) in paths {
            let c = call(&st, m, uri, Some(&token(&alice)), body.clone()).await;
            assert_eq!(c.status, StatusCode::OK, "[{n}] control {m} {uri}: {}", c.text);
            assert_eq!(c.json["auth"], json!(true), "[{n}] control {m} {uri}: {}", c.text);
            let r = call(&st, m, uri, Some(&dw), body).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] WR {m} {uri}: {}", r.text);
            assert_eq!(
                r.json["auth"],
                json!(false),
                "[{n}] WR {m} {uri}: the raw delegated bearer is withheld: {}",
                r.text
            );
        }
    }
}

// =========================================================================
// D4 - a trusted identity header together with a delegated bearer
// =========================================================================

fn trusted_state(store: &Arc<dyn Store>) -> Arc<AppState> {
    build(
        store.clone(),
        Cfg {
            trusted: crate::auth::TrustedHeaders { subject_header: Some("x-auth-user".into()), ..Default::default() },
            ..Cfg::default()
        },
    )
}

/// D4 "Recognition": a request carrying BOTH a trusted identity header and a
/// bearer whose `aud` contains `restact-delegated` is `401` (otherwise the proxy's
/// identity would win and run with none of the grant's bounds). The header may name
/// the subject, the actor or anyone. Control: the same delegated token WITHOUT the
/// header is served; and the same header with an ORDINARY bearer behaves as today
/// (the header's identity is the principal). Kills: the refusal in
/// `authenticate_request_inner` (the header branch winning silently).
async fn d4_trusted_header_with_a_delegated_bearer_is_401() {
    for b in backends() {
        let n = b.name;
        let st = trusted_state(&b.store);
        let (alice, bob, hdr) = (uniq("alice"), uniq("bob"), uniq("hdr"));
        let obj = mine(&st, &token(&alice)).await;
        // Today's behaviour for an ordinary bearer + header: the header's identity wins.
        let hobj = uniq("ws");
        let put = send_h(
            &st,
            "PUT",
            &format!("/act/{hobj}"),
            None,
            &[("x-auth-user", &hdr)],
            Some(json!({"k": "v", "$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"]}})),
        )
        .await;
        assert_eq!(put.status, StatusCode::CREATED, "[{n}] setup via the header: {}", put.text);
        let r = send_h(&st, "GET", &format!("/act/{hobj}"), Some(&token(&alice)), &[("x-auth-user", &hdr)], None).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "[{n}] ordinary bearer + header: the header principal reads its object: {}",
            r.text
        );
        let (_g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        let uri = format!("/act/{obj}");
        assert_eq!(
            send_h(&st, "GET", &uri, Some(&dt), &[], None).await.status,
            StatusCode::OK,
            "[{n}] control: no header"
        );
        for who in [alice.as_str(), bob.as_str(), hdr.as_str()] {
            let r = send_h(&st, "GET", &uri, Some(&dt), &[("x-auth-user", who)], None).await;
            unauth(&r, &format!("[{n}] header {who} + delegated bearer"));
        }
        // The refusal reads `aud` without verifying: a forged-signature delegated-aud
        // bearer is refused too (it can only refuse).
        let forged = crate::auth::mint_hs256(
            &json!({"sub": alice, "aud": crate::auth::DELEGATED_AUD, "exp": 9_999_999_999u64}),
            b"not-the-key",
        );
        unauth(
            &send_h(&st, "GET", &uri, Some(&forged), &[("x-auth-user", &hdr)], None).await,
            &format!("[{n}] unverifiable delegated aud + header"),
        );
        // The array form of `aud` (RFC 7519 §4.1.3) names the audience too.
        let forged_arr = crate::auth::mint_hs256(
            &json!({"sub": alice, "aud": ["other", crate::auth::DELEGATED_AUD], "exp": 9_999_999_999u64}),
            b"not-the-key",
        );
        unauth(
            &send_h(&st, "GET", &uri, Some(&forged_arr), &[("x-auth-user", &hdr)], None).await,
            &format!("[{n}] array-aud delegated bearer + header"),
        );
    }
}

// =========================================================================
// D4 - the delegation record is never a field of Principal
// =========================================================================

/// D4 step 4: "It is never a field of `Principal`" (a switch or hook that builds a
/// principal with `..Default::default()` would drop it silently). A compile-time
/// pin: this exhaustive destructure stops compiling the moment a field is added.
/// Green today; it is a tripwire, not a red test.
#[test]
fn d4_principal_carries_no_delegation_field() {
    let crate::auth::Principal { subject: _, scopes: _, roles: _, groups: _, claims: _, sub_scope: _ } =
        crate::auth::Principal::anonymous();
}

/// A deployment (`POST /act/modules`, management.rs `upload_module_inner`) is a
/// change (D5): `403` `delegation-bound` under a read-only grant, before the body
/// or the verb name is looked at. A write grant is not refused with the code (the
/// ordinary validation answers). Added later: the original list had no
/// test for this one site.
async fn deleg_readonly_deployment_is_a_change() {
    for b in backends() {
        let n = b.name;
        let st = st_of(&b.store);
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let uri = format!("/act/modules?verb={}:v&kind=action", uniq("dep"));
        let r = call(&st, "POST", &uri, Some(&token(&alice)), Some(json!({}))).await;
        assert_ne!(code(&r), "delegation-bound", "[{n}] control, ordinary bearer: {}", r.text);
        let (_g, dt) = deleg(&st, &token(&alice), &bob, ro()).await;
        bound(&call(&st, "POST", &uri, Some(&dt), Some(json!({}))).await, &format!("[{n}] deploy, RO"));
        let (_g2, dw) = deleg(&st, &token(&alice), &bob, wr()).await;
        let r = call(&st, "POST", &uri, Some(&dw), Some(json!({}))).await;
        assert_ne!(code(&r), "delegation-bound", "[{n}] deploy, write grant: {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn d7_native_header_delegated_deployment_cases() {
    crate::tests::test_support::run_async_cases!(
        d7_native_header_withholds_authorization_under_delegation,
        d4_trusted_header_with_a_delegated_bearer_is_401,
        deleg_readonly_deployment_is_a_change,
    );
}
