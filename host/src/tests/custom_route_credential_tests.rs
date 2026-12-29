//! restact#419 (a custom route answers 401 for a credential that is sent but fails)
//! and restact#199 (a static embedder route under `/act` must not shadow the object
//! plane). Written FIRST (TDD).
//!
//! #419 rule: a request that PRESENTS a credential which fails verification (a forged
//! or expired bearer, an OIDC token that does not verify, a credential whose subject
//! the host refuses) gets the same `401` Problem Details body as `/act` answers, before
//! the handler runs. A request with NO credential still reaches the handler as
//! anonymous, so a public custom route keeps working. A delegated-audience bearer keeps
//! its current answer (`403 delegation-bound` where delegation is live, `401` where it
//! is not) and the handler never runs.
//!
//! #199 rule: `HostBuilder::register_route` records a path at or under `/act` and the
//! host refuses to start (`check_routes`), so the object at that path stays reachable
//! and the handler never runs. Routes beside `/act` (`/actbeta`, `/health`) are untouched.
//!
//! restactd#1120 rule: a code the host does not send for a route is replaced by `route-error`, and the log says so.
//!
//! Every test name starts with `cr419_`, `cr199_` or `cr1120_`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::json;

use crate::tests::grants_exchange_tests::{xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{backends, call, create, token, uniq, Resp, SECRET};
use crate::tests::sec_principal_tests::{build, stock, trusted_x_user, Cfg, OidcKey};

/// What the handler saw: how many times it ran and, per run, the subject the host
/// resolved for the request (`None` = anonymous).
#[derive(Clone, Default)]
struct Probe {
    hits: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Option<String>>>>,
}

impl Probe {
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
    fn last(&self) -> Option<Option<String>> {
        self.seen.lock().expect("seen").last().cloned()
    }
}

/// A router over `st` with `GET` and `POST` `path` bound to a recording handler.
fn app_with(st: &Arc<crate::app_state::AppState>, path: &str, probe: &Probe) -> axum::Router {
    let mk = || -> crate::RouteHandler {
        let p = probe.clone();
        Arc::new(move |rc: crate::RouteContext| {
            p.hits.fetch_add(1, Ordering::SeqCst);
            p.seen.lock().expect("seen").push(rc.principal.subject.clone());
            Ok(crate::RouteResponse::json(b"{\"ran\":true}".to_vec()))
        })
    };
    let mut b = crate::HostBuilder::new().register_route("GET", path, mk()).register_route("POST", path, mk());
    crate::build_router(st.clone(), b.take_routes())
}

async fn via(app: &axum::Router, method: &str, uri: &str, tok: Option<&str>, hs: &[(&str, &str)]) -> Resp {
    let (ct, body) = if method == "POST" { (Some("application/json"), "{}") } else { (None, "") };
    crate::tests::sec_principal_tests::rq(app.clone(), method, uri, tok, hs, ct, body).await
}

/// The custom route must answer exactly what `/act` answers for the same credential,
/// and the handler must not have run.
async fn assert_refused_like_act(
    st: &Arc<crate::app_state::AppState>,
    app: &axum::Router,
    probe: &Probe,
    tok: Option<&str>,
    hs: &[(&str, &str)],
    what: &str,
) {
    let act = stock(st, "GET", "/act/cr419-reference", tok, hs, None).await;
    assert_eq!(
        act.status,
        StatusCode::UNAUTHORIZED,
        "{what}: reference: /act must refuse this credential: {}",
        act.text
    );
    let before = probe.hits();
    for method in ["GET", "POST"] {
        let r = via(app, method, "/cr419/ping", tok, hs).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "{what}: {method} custom route: want 401, got {}: {}",
            r.status,
            r.text
        );
        assert_eq!(r.text, act.text, "{what}: {method} custom route body differs from the /act body");
        assert_eq!(r.json["restact_code"], json!("unauthorized"), "{what}: {}", r.text);
        assert_eq!(
            r.headers.get(axum::http::header::WWW_AUTHENTICATE).and_then(|v| v.to_str().ok()),
            Some("Bearer"),
            "{what}: {method} the 401 carries the Bearer challenge"
        );
    }
    assert_eq!(probe.hits(), before, "{what}: the handler ran for a failed credential");
}

/// The controls: no credential reaches the handler as anonymous; a good credential
/// reaches it as that subject. Proves the route is wired (so a red run above is the
/// downgrade and not a broken harness).
async fn assert_controls(app: &axum::Router, probe: &Probe, good: (Option<&str>, &[(&str, &str)], &str), what: &str) {
    let n = probe.hits();
    let r = via(app, "GET", "/cr419/ping", None, &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{what}: control: no credential must reach the handler: {}", r.text);
    assert_eq!(probe.hits(), n + 1, "{what}: control: the handler ran");
    assert_eq!(probe.last(), Some(None), "{what}: control: no credential runs as anonymous");
    let r = via(app, "GET", "/cr419/ping", good.0, good.1).await;
    assert_eq!(r.status, StatusCode::OK, "{what}: control: a good credential: {}", r.text);
    assert_eq!(probe.last(), Some(Some(good.2.to_string())), "{what}: control: a good credential runs as its subject");
}

// =========================================================================
// #419
// =========================================================================

/// HS256: a forged signature, an expired token and a refused subject (`anonymous`)
/// are all `401` on a custom route with the /act body, handler not run.
#[tokio::test(flavor = "multi_thread")]
async fn cr419_hs256_failed_credential_is_401_and_the_handler_never_runs() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let probe = Probe::default();
        let app = app_with(&st, "/cr419/ping", &probe);
        let alice = uniq("alice");
        assert_controls(&app, &probe, (Some(&token(&alice)), &[], &alice), &format!("[{n}] hs256")).await;

        let now = crate::store::now_unix();
        let forged = crate::auth::mint_hs256(
            &json!({"sub": "alice", "exp": now + 600}),
            b"not-the-host-secret-0123456789abcdef",
        );
        let expired = crate::auth::mint_hs256(&json!({"sub": "alice", "exp": now - 600}), SECRET);
        let anon = token("anonymous");
        assert_refused_like_act(&st, &app, &probe, Some(&forged), &[], &format!("[{n}] forged signature")).await;
        assert_refused_like_act(&st, &app, &probe, Some(&expired), &[], &format!("[{n}] expired")).await;
        assert_refused_like_act(&st, &app, &probe, Some(&anon), &[], &format!("[{n}] refused subject")).await;
        assert_refused_like_act(&st, &app, &probe, Some("not-a-jwt"), &[], &format!("[{n}] malformed bearer")).await;
    }
}

/// OIDC: a token that does not verify and a verified token whose subject is refused
/// are `401` on a custom route, handler not run; a good token and no token still work.
#[tokio::test(flavor = "multi_thread")]
async fn cr419_oidc_failed_credential_is_401_and_the_handler_never_runs() {
    let key = OidcKey::generate();
    let (good, anon) = (key.token("alice@example.com"), key.token("anonymous"));
    let mut damaged = good.clone();
    let last = damaged.pop().unwrap();
    damaged.push(if last == 'A' { 'B' } else { 'A' });
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { oidc: Some(key.jwks.clone()), ..Cfg::default() });
        let probe = Probe::default();
        let app = app_with(&st, "/cr419/ping", &probe);
        assert_controls(&app, &probe, (Some(&good), &[], "alice@example.com"), &format!("[{n}] oidc")).await;
        assert_refused_like_act(&st, &app, &probe, Some(&damaged), &[], &format!("[{n}] oidc damaged signature")).await;
        assert_refused_like_act(&st, &app, &probe, Some(&anon), &[], &format!("[{n}] oidc refused subject")).await;
    }
}

/// Trusted identity header: a refused subject is `401` (the header path has no other
/// failure), handler not run; an ordinary header and no header still work.
#[tokio::test(flavor = "multi_thread")]
async fn cr419_trusted_header_refused_subject_is_401_and_the_handler_never_runs() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { trusted: trusted_x_user(), ..Cfg::default() });
        let probe = Probe::default();
        let app = app_with(&st, "/cr419/ping", &probe);
        assert_controls(&app, &probe, (None, &[("X-Forwarded-User", "alice")], "alice"), &format!("[{n}] header"))
            .await;
        for v in ["anonymous", "  anonymous  "] {
            assert_refused_like_act(
                &st,
                &app,
                &probe,
                None,
                &[("X-Forwarded-User", v)],
                &format!("[{n}] header {v:?}"),
            )
            .await;
        }
    }
}

/// A refused subject on a custom route is indistinguishable from a forged token there
/// (both `401`, same body): the reservation is no oracle on this surface either.
#[tokio::test(flavor = "multi_thread")]
async fn cr419_refused_subject_and_forged_token_answer_alike_on_a_custom_route() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let probe = Probe::default();
        let app = app_with(&st, "/cr419/ping", &probe);
        let now = crate::store::now_unix();
        let forged = crate::auth::mint_hs256(
            &json!({"sub": "alice", "exp": now + 600}),
            b"not-the-host-secret-0123456789abcdef",
        );
        let a = via(&app, "GET", "/cr419/ping", Some(&forged), &[]).await;
        let b2 = via(&app, "GET", "/cr419/ping", Some(&token("anonymous")), &[]).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "[{n}] forged: {}", a.text);
        assert_eq!(b2.status, StatusCode::UNAUTHORIZED, "[{n}] refused subject: {}", b2.text);
        assert_eq!(a.text, b2.text, "[{n}] the two refusals differ");
        assert_eq!(probe.hits(), 0, "[{n}] the handler ran");
    }
}

/// A delegated-audience bearer keeps its current answer on a custom route: `403
/// delegation-bound` where delegation is live (a real delegated token), `401` where the
/// host does not recognise delegation. The handler never runs in either case.
#[tokio::test(flavor = "multi_thread")]
async fn cr419_delegated_audience_bearer_keeps_its_current_answer() {
    for b in backends() {
        let n = b.name;
        // Delegation live: a real delegated token.
        let st = crate::tests::grants_tests::state_on(b.store.clone());
        let g = create(&st, &token("alice"), "bob", json!({"read_only": false})).await;
        let id = g["id"].as_str().expect("grant id").to_string();
        let x = xchg(&st, &id, &token("bob"), ACCESS_TYPE).await;
        assert_eq!(x.status, StatusCode::OK, "[{n}] exchange: {}", x.text);
        let dt = x.json["access_token"].as_str().expect("access_token").to_string();
        // The delegated token really is live on /act (so the 403 below is the surface rule).
        let ok = call(&st, "GET", &format!("/act/{}", uniq("cr419-live")), Some(&dt), None).await;
        assert_ne!(
            ok.status,
            StatusCode::UNAUTHORIZED,
            "[{n}] control: the delegated token is live on /act: {}",
            ok.text
        );
        let probe = Probe::default();
        let app = app_with(&st, "/cr419/ping", &probe);
        let r = via(&app, "GET", "/cr419/ping", Some(&dt), &[]).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] delegation live: {}", r.text);
        assert_eq!(r.json["restact_code"], json!("delegation-bound"), "[{n}] {}", r.text);
        assert_eq!(probe.hits(), 0, "[{n}] delegation live: the handler ran");

        // Delegation off: the host recognises no delegated token; the bearer is refused 401.
        let off = build(b.store.clone(), Cfg { off: true, ..Cfg::default() });
        let probe = Probe::default();
        let app = app_with(&off, "/cr419/ping", &probe);
        let now = crate::store::now_unix();
        let fake = crate::auth::mint_hs256(
            &json!({"sub": "alice", "aud": crate::auth::DELEGATED_AUD, "exp": now + 600}),
            SECRET,
        );
        let r = via(&app, "GET", "/cr419/ping", Some(&fake), &[]).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] delegation off: {}", r.text);
        assert_eq!(probe.hits(), 0, "[{n}] delegation off: the handler ran");
    }
}

// =========================================================================
// #199
// =========================================================================

/// A route at or under `/act` is refused at registration and the host refuses to
/// start: `check_routes` (what `serve()` runs) names the path. Nothing is mounted,
/// so the object at that path stays reachable and the handler never runs.
#[tokio::test(flavor = "multi_thread")]
async fn cr199_a_route_under_act_does_not_shadow_an_object() {
    let noop = || -> crate::RouteHandler {
        Arc::new(|_rc: crate::RouteContext| Ok(crate::RouteResponse::json(b"{}".to_vec())))
    };
    for path in ["/act", "/act/", "/act/cr199x", "/act/cr199y/{id}"] {
        let hb = crate::HostBuilder::new().register_route("GET", path, noop());
        let err = hb.check_routes().expect_err("a route under /act must fail the startup check");
        assert!(err.contains(path), "{path}: the error must name the path: {err}");
    }
    assert!(crate::HostBuilder::new().register_route("GET", "/cr199/ok", noop()).check_routes().is_ok());
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let alice = token("alice");
        for (path, uri) in [("/act/cr199x", "/act/cr199x"), ("/act/cr199y/{id}", "/act/cr199y/1")] {
            let probe = Probe::default();
            let app = app_with(&st, path, &probe);
            let put = stock(&st, "PUT", uri, Some(&alice), &[], Some(json!({"k": "stored"}))).await;
            assert_eq!(put.status, StatusCode::CREATED, "[{n}] {path}: PUT: {}", put.text);
            let got = via(&app, "GET", uri, Some(&alice), &[]).await;
            assert_eq!(got.status, StatusCode::OK, "[{n}] {path}: GET: {}", got.text);
            assert_eq!(got.json["k"], json!("stored"), "[{n}] {path}: the route shadowed the object: {}", got.text);
            assert_eq!(probe.hits(), 0, "[{n}] {path}: the handler ran");
        }
    }
}

/// Only a Bearer credential is the host's to judge on a custom route. A different
/// scheme (an HTTP signature, Basic) or an empty bearer reaches the handler as
/// anonymous, so a federation route can still verify its own scheme.
#[tokio::test(flavor = "multi_thread")]
async fn cr419_other_schemes_and_an_empty_bearer_reach_the_handler_as_anonymous() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let probe = Probe::default();
        let app = app_with(&st, "/cr419/ping", &probe);
        for (i, auth) in ["Signature keyId=\"k\",signature=\"s\"", "Basic YTpi", "Bearer "].into_iter().enumerate() {
            let r = via(&app, "GET", "/cr419/ping", None, &[("Authorization", auth)]).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {auth:?}: {}", r.text);
            assert_eq!(probe.hits(), i + 1, "[{n}] {auth:?}: the handler did not run");
            assert_eq!(probe.last(), Some(None), "[{n}] {auth:?}: runs as anonymous");
        }
    }
}

/// Controls: a route that merely looks like `/act` (`/actbeta/x`, `/actx`, `/health/act/x`)
/// and an ordinary root route still register and run, so the refusal is exactly the
/// `/act` namespace and not a prefix-string match.
#[tokio::test(flavor = "multi_thread")]
async fn cr199_routes_beside_act_still_register() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        for path in ["/actbeta/x", "/actx", "/health/act/x", "/cr199/ok"] {
            let probe = Probe::default();
            let app = app_with(&st, path, &probe);
            let r = via(&app, "GET", path, None, &[]).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}] {path}: {}", r.text);
            assert_eq!(probe.hits(), 1, "[{n}] {path}: the handler did not run");
        }
    }
}

/// A replaced code leaves one warning with the path as registered and the code, cut and on one line, and nothing of the
/// request or of the error's detail. A code that is sent, and an error that names none, leave no line.
#[tokio::test]
async fn cr1120_a_replaced_code_is_logged_with_its_route_and_nothing_of_the_request() {
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
        tracing_subscriber::registry(),
        layer.clone(),
    ));
    let b = backends().into_iter().next().expect("a backend");
    let st = build(b.store.clone(), Cfg::default());
    let long = format!("bad\nline\u{202e}{}", "x".repeat(2 * crate::failure::TEXT_MAX_BYTES));
    let cases: [(Option<&str>, &str, Option<&str>); 6] = [
        (None, "route-error", None),
        (Some("route-error"), "route-error", None),
        (Some("not-found"), "not-found", None),
        (Some("not-fuond"), "route-error", Some("not-fuond")),
        (Some("request-in-flight"), "route-error", Some("request-in-flight")),
        (Some(&long), "route-error", Some("bad\\x0aline\\u{202e}xxx")),
    ];
    for (named, sent, logged) in cases {
        let code = named.map(str::to_string);
        let handler: crate::RouteHandler = Arc::new(move |_| {
            let e = crate::RouteError::new(409, "zq7detail");
            Err(match &code {
                Some(c) => e.with_code(c.clone()),
                None => e,
            })
        });
        let mut hb = crate::HostBuilder::new().register_route("GET", "/cr1120/{id}", handler);
        let app = crate::build_router(st.clone(), hb.take_routes());
        let seen = layer.events().len();
        let r = via(&app, "GET", "/cr1120/zq7id?q=zq7query", None, &[("x-probe", "zq7header")]).await;
        assert_eq!((r.status, &r.json["restact_code"]), (StatusCode::CONFLICT, &json!(sent)), "{}", r.text);
        let lines: Vec<_> = layer.events()[seen..]
            .iter()
            .filter(|e| e.level == "WARN" && e.target == crate::telemetry::facade::TARGET_INVOKE)
            .map(|e| e.fields.get("message").cloned().unwrap_or_default())
            .collect();
        let Some(logged) = logged else {
            assert!(lines.is_empty(), "{sent}: nothing was replaced: {lines:?}");
            continue;
        };
        assert_eq!(lines.len(), 1, "one warning for one replaced code: {lines:?}");
        let line = &lines[0];
        assert!(line.contains("custom route GET /cr1120/{id} "), "the path as registered: {line}");
        assert!(line.contains(&format!("replaced by route-error: {logged}")), "the code, escaped: {line}");
        assert!(line.len() < crate::failure::TEXT_MAX_BYTES + 256, "the code is cut: {} bytes", line.len());
        assert!(!line.contains("zq7") && !line.contains('\n'), "nothing of the request, on one line: {line}");
    }
}
