//! The pre-permit classifier `edge_auth::budget_class` (ADR-0170 D3): which requests count against
//! the anonymous shares. A request is classed by a subject only when the identity chain would
//! authenticate that same non-anonymous principal; everything else is anonymous, so drift between the
//! two costs fairness, never authority.
//!
//! `budget_class(&AppState, &HeaderMap) -> Option<Verified>` is async and runs inside
//! `with_delegation_recognised`, like the chain. Every cell has authentication configured and runs
//! on a multi-thread runtime (OIDC verifies on the blocking pool).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::app_state::AppState;
use crate::edge_auth::Verified;
use crate::store::MemStore;
use crate::tests::grants_tests::{token, SECRET};
use crate::tests::sec_principal_tests::{build, trusted_x_user, Cfg, OidcKey};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use base64::Engine as _;
use serde_json::{json, Value};
use std::sync::Arc;

const FAR: u64 = 9_999_999_999;
const TRUSTED: &str = "X-Forwarded-User";

fn state(cfg: Cfg) -> Arc<AppState> {
    build(Arc::new(MemStore::new()), cfg)
}

fn hs(claims: Value) -> String {
    crate::auth::mint_hs256(&claims, SECRET)
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.append(HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
    }
    h
}

fn bearer(tok: &str) -> HeaderMap {
    headers(&[("authorization", &format!("Bearer {tok}"))])
}

/// A delegated token this host never issued a grant for: the classifier must not need the grant.
fn delegated(sub: &str, act: &str, exp: u64) -> String {
    hs(json!({"sub": sub, "aud": crate::auth::DELEGATED_AUD, "act": {"sub": act}, "grant": "g-none", "exp": exp}))
}

async fn classify(st: &Arc<AppState>, recognised: bool, h: &HeaderMap) -> Option<Verified> {
    crate::with_delegation_recognised(recognised, crate::edge_auth::budget_class(st, h)).await
}

fn who(v: &Option<Verified>) -> Option<(String, Option<String>)> {
    v.as_ref().map(|v| (v.subject.clone(), v.actor.clone()))
}

fn subject(sub: &str) -> Option<(String, Option<String>)> {
    Some((sub.to_string(), None))
}

#[tokio::test(flavor = "multi_thread")]
async fn k1_no_credential_is_anonymous() {
    let st = state(Cfg::default());
    assert!(classify(&st, false, &HeaderMap::new()).await.is_none());
    assert!(classify(&st, true, &HeaderMap::new()).await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn k2_a_malformed_credential_is_anonymous_not_a_subject() {
    let st = state(Cfg::default());
    for (name, h) in [
        ("junk bearer", bearer("junk")),
        ("empty bearer", headers(&[("authorization", "Bearer")])),
        ("basic", headers(&[("authorization", "Basic dXNlcg==")])),
        ("bare value", headers(&[("authorization", "junk")])),
    ] {
        assert!(classify(&st, false, &h).await.is_none(), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn k3_a_valid_hs256_token_is_its_subject() {
    let st = state(Cfg::default());
    assert_eq!(who(&classify(&st, false, &bearer(&token("alice"))).await), subject("alice"));
}

#[tokio::test(flavor = "multi_thread")]
async fn k4_an_hs256_token_the_chain_would_refuse_is_anonymous() {
    let st = state(Cfg::default());
    let b64 = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
    let alg_none =
        format!("{}.{}.", b64(r#"{"alg":"none","typ":"JWT"}"#), b64(&json!({"sub": "alice", "exp": FAR}).to_string()));
    for (name, tok) in [
        ("expired", hs(json!({"sub": "alice", "exp": 1000}))),
        (
            "wrong secret",
            crate::auth::mint_hs256(&json!({"sub": "alice", "exp": FAR}), b"another-secret-0123456789abcdef"),
        ),
        ("alg none", alg_none),
        ("no subject", hs(json!({"exp": FAR}))),
    ] {
        assert!(classify(&st, false, &bearer(&tok)).await.is_none(), "{name}");
    }
}

/// The classifier applies the state's lifetime cap like the chain: a token with no `exp`, or one over
/// the cap, is anonymous; the same over-cap token is classed by its subject with the cap off.
#[tokio::test(flavor = "multi_thread")]
async fn k4b_the_lifetime_cap_reaches_the_classifier() {
    let now = crate::store::now_unix();
    let mut st = state(Cfg::default());
    Arc::get_mut(&mut st).expect("an unshared state").jwt_max_ttl = Some(3600);
    let within = hs(json!({"sub": "alice", "exp": now + 300}));
    let over = hs(json!({"sub": "alice", "exp": now + 7200}));
    let none = hs(json!({"sub": "alice"}));
    assert_eq!(who(&classify(&st, false, &bearer(&within)).await), subject("alice"), "control: within the cap");
    assert!(classify(&st, false, &bearer(&over)).await.is_none(), "over the cap");
    assert!(classify(&st, false, &bearer(&none)).await.is_none(), "no exp");
    Arc::get_mut(&mut st).expect("an unshared state").jwt_max_ttl = None;
    assert_eq!(who(&classify(&st, false, &bearer(&over)).await), subject("alice"), "control: the cap off");
    assert!(classify(&st, false, &bearer(&none)).await.is_none(), "no exp is refused with the cap off too");
}

#[tokio::test(flavor = "multi_thread")]
async fn k5_a_subject_the_rules_refuse_is_anonymous() {
    let st = state(Cfg::default());
    for sub in ["anonymous", "a\u{1}b", "a\tb"] {
        assert!(classify(&st, false, &bearer(&token(sub))).await.is_none(), "{sub:?}");
        assert!(classify(&st, true, &bearer(&token(sub))).await.is_none(), "{sub:?} while delegation is recognised");
    }
    assert!(
        classify(&st, true, &bearer(&token("client:x"))).await.is_none(),
        "client: is reserved while delegation is recognised"
    );
    assert_eq!(
        who(&classify(&st, false, &bearer(&token("client:x"))).await),
        subject("client:x"),
        "control: not reserved otherwise"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn k6_a_sub_token_is_anonymous_whatever_its_subject() {
    let st = state(Cfg::default());
    let t = hs(json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "k6/", "exp": FAR}));
    for recognised in [false, true] {
        assert!(classify(&st, recognised, &bearer(&t)).await.is_none(), "recognised={recognised}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn k7_a_delegated_token_is_its_subject_and_actor_without_a_grant_read() {
    let st = state(Cfg::default());
    let t = delegated("alice", "client:abc", FAR);
    let v = classify(&st, true, &bearer(&t)).await;
    assert_eq!(who(&v), Some(("alice".to_string(), Some("client:abc".to_string()))), "no grant exists in the store");
    assert!(classify(&st, false, &bearer(&t)).await.is_none(), "delegation not recognised");
    assert!(
        classify(&st, true, &bearer(&delegated("anonymous", "client:abc", FAR))).await.is_none(),
        "subject anonymous"
    );
    assert!(classify(&st, true, &bearer(&delegated("alice", "client:abc", 1000))).await.is_none(), "expired");
}

#[tokio::test(flavor = "multi_thread")]
async fn k8_the_trusted_header_follows_the_chains_order_and_rules() {
    let st = state(Cfg { trusted: trusted_x_user(), reserved_prefixes: "agent:", ..Cfg::default() });
    assert_eq!(who(&classify(&st, false, &headers(&[(TRUSTED, "alice")])).await), subject("alice"));
    let with_delegated =
        headers(&[(TRUSTED, "alice"), ("authorization", &format!("Bearer {}", delegated("alice", "client:abc", FAR)))]);
    assert!(
        classify(&st, true, &with_delegated).await.is_none(),
        "a delegated bearer beside the proxy's identity is refused"
    );
    assert!(classify(&st, false, &headers(&[(TRUSTED, "agent:x")])).await.is_none(), "reserved prefix");
    assert!(classify(&st, false, &headers(&[(TRUSTED, "a:b")])).await.is_none(), "colon");
    let empty_then_bearer = headers(&[(TRUSTED, ""), ("authorization", &format!("Bearer {}", token("bob")))]);
    assert_eq!(
        who(&classify(&st, false, &empty_then_bearer).await),
        subject("bob"),
        "an empty header falls through to a valid bearer"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn k9_an_oidc_token_is_its_subject_only_when_it_verifies_and_passes_the_subject_rules() {
    let key = OidcKey::generate();
    let st = state(Cfg { oidc: Some(key.jwks.clone()), reserved_prefixes: "agent:", ..Cfg::default() });
    assert_eq!(
        who(&classify(&st, false, &bearer(&key.token("alice@example.com"))).await),
        subject("alice@example.com")
    );
    let now = crate::store::now_unix();
    let mut damaged = key.token("alice@example.com");
    let last = damaged.pop().unwrap();
    damaged.push(if last == 'A' { 'B' } else { 'A' });
    for (name, tok) in [
        ("bad signature", damaged),
        ("wrong audience", key.token_with("alice", json!({"aud": "someone-else"}))),
        ("expired", key.token_with("alice", json!({"exp": now - 3600, "nbf": now - 7200, "iat": now - 7200}))),
        ("delegated audience", key.token_with("alice", json!({"aud": crate::auth::DELEGATED_AUD}))),
        ("reserved prefix", key.token("agent:x")),
        ("colon in the subject", key.token("a:b")),
    ] {
        assert!(classify(&st, false, &bearer(&tok)).await.is_none(), "{name}");
    }
    assert_eq!(
        who(&classify(&st, false, &bearer(&token("bob"))).await),
        subject("bob"),
        "an HS256 token on the OIDC header falls through to HS256"
    );
}

/// Every K1-K9 credential, as request headers.
fn cases(key: &OidcKey) -> Vec<(&'static str, HeaderMap)> {
    let now = crate::store::now_unix();
    let mut damaged = key.token("alice@example.com");
    let last = damaged.pop().unwrap();
    damaged.push(if last == 'A' { 'B' } else { 'A' });
    let b64 = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
    let alg_none =
        format!("{}.{}.", b64(r#"{"alg":"none","typ":"JWT"}"#), b64(&json!({"sub": "alice", "exp": FAR}).to_string()));
    let dele = delegated("alice", "client:abc", FAR);
    let bearer_hdr = |tok: &str| format!("Bearer {tok}");
    vec![
        ("none", HeaderMap::new()),
        ("junk", bearer("junk")),
        ("empty bearer", headers(&[("authorization", "Bearer")])),
        ("basic", headers(&[("authorization", "Basic dXNlcg==")])),
        ("bare", headers(&[("authorization", "junk")])),
        ("hs alice", bearer(&token("alice"))),
        ("hs expired", bearer(&hs(json!({"sub": "alice", "exp": 1000})))),
        (
            "hs wrong secret",
            bearer(&crate::auth::mint_hs256(&json!({"sub": "alice", "exp": FAR}), b"another-secret-0123456789abcdef")),
        ),
        ("hs alg none", bearer(&alg_none)),
        ("hs no subject", bearer(&hs(json!({"exp": FAR})))),
        ("hs anonymous", bearer(&token("anonymous"))),
        ("hs control", bearer(&token("a\u{1}b"))),
        ("hs client", bearer(&token("client:x"))),
        ("hs reserved prefix", bearer(&token("agent:x"))),
        ("hs colon", bearer(&token("a:b"))),
        (
            "sub-token",
            bearer(&hs(json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "k/", "exp": FAR}))),
        ),
        ("delegated, no grant", bearer(&dele)),
        ("delegated anonymous", bearer(&delegated("anonymous", "client:abc", FAR))),
        ("delegated expired", bearer(&delegated("alice", "client:abc", 1000))),
        ("trusted alice", headers(&[(TRUSTED, "alice")])),
        ("trusted and delegated", headers(&[(TRUSTED, "alice"), ("authorization", &bearer_hdr(&dele))])),
        ("trusted reserved prefix", headers(&[(TRUSTED, "agent:x")])),
        ("trusted colon", headers(&[(TRUSTED, "a:b")])),
        ("trusted empty then bearer", headers(&[(TRUSTED, ""), ("authorization", &bearer_hdr(&token("bob")))])),
        ("trusted and hs", headers(&[(TRUSTED, "alice"), ("authorization", &bearer_hdr(&token("bob")))])),
        ("oidc alice", bearer(&key.token("alice@example.com"))),
        ("oidc bad signature", bearer(&damaged)),
        ("oidc wrong audience", bearer(&key.token_with("alice", json!({"aud": "someone-else"})))),
        (
            "oidc expired",
            bearer(&key.token_with("alice", json!({"exp": now - 3600, "nbf": now - 7200, "iat": now - 7200}))),
        ),
        ("oidc delegated audience", bearer(&key.token_with("alice", json!({"aud": crate::auth::DELEGATED_AUD})))),
        ("oidc reserved prefix", bearer(&key.token("agent:x"))),
        ("oidc colon", bearer(&key.token("a:b"))),
        ("oidc no subject", bearer(&key.token_with("alice", json!({"sub": null})))),
        (
            "delegated, no act",
            bearer(&hs(json!({"sub": "alice", "aud": crate::auth::DELEGATED_AUD, "grant": "g-none", "exp": FAR}))),
        ),
        (
            "delegated, no grant claim",
            bearer(&hs(
                json!({"sub": "alice", "aud": crate::auth::DELEGATED_AUD, "act": {"sub": "client:abc"}, "exp": FAR}),
            )),
        ),
        (
            "delegated, no subject",
            bearer(&hs(
                json!({"aud": crate::auth::DELEGATED_AUD, "act": {"sub": "client:abc"}, "grant": "g-none", "exp": FAR}),
            )),
        ),
    ]
}

/// The one allowed divergence: a delegated token whose signature verifies but whose grant is absent, on a
/// host that recognises delegation and where no trusted header takes precedence. The chain reads the
/// grant and refuses; the classifier does not read it.
fn is_delegated_without_grant_check(st: &AppState, h: &HeaderMap) -> bool {
    let trusted_wins = st.trusted_headers.subject_header.is_some() && h.contains_key(TRUSTED);
    st.jwt_secret.is_some()
        && !trusted_wins
        && crate::edge_auth::bearer_token(h)
            .and_then(|t| crate::auth::verified_delegated_claims(t, SECRET, crate::store::now_unix(), None))
            .is_some_and(|c| c.sub.is_some_and(|s| s != "anonymous") && c.act_sub.is_some() && c.grant.is_some())
}

/// Never more generous than the chain: a subject only where the chain authenticates that same
/// non-anonymous principal with no sub-token scope.
#[tokio::test(flavor = "multi_thread")]
async fn k10_the_classifier_never_outranks_the_chain() {
    let key = OidcKey::generate();
    type MakeCfg = Box<dyn Fn(&OidcKey) -> Cfg>;
    let configs: Vec<(&str, MakeCfg)> = vec![
        ("hs256", Box::new(|_| Cfg::default())),
        ("oidc", Box::new(|k| Cfg { oidc: Some(k.jwks.clone()), no_secret: true, ..Cfg::default() })),
        ("oidc and hs256", Box::new(|k| Cfg { oidc: Some(k.jwks.clone()), ..Cfg::default() })),
        ("trusted header and hs256", Box::new(|_| Cfg { trusted: trusted_x_user(), ..Cfg::default() })),
        ("delegation off", Box::new(|_| Cfg { off: true, trusted: trusted_x_user(), ..Cfg::default() })),
        (
            "oidc, hs256 and reserved prefixes",
            Box::new(|k| Cfg {
                oidc: Some(k.jwks.clone()),
                trusted: trusted_x_user(),
                reserved_prefixes: "agent:",
                ..Cfg::default()
            }),
        ),
    ];
    let mut divergences = 0;
    let mut checked = 0;
    for (cfg_name, make) in &configs {
        let st = state(make(&key));
        let recognised: &[bool] = if st.delegation_enabled { &[false, true] } else { &[false] };
        for &rec in recognised {
            for (case, h) in cases(&key) {
                let what = format!("[{cfg_name}, recognised={rec}] {case}");
                let (chain, class) = crate::with_delegation_recognised(rec, async {
                    (crate::authenticate_request_inner(&st, &h).await, crate::edge_auth::budget_class(&st, &h).await)
                })
                .await;
                checked += 1;
                match chain {
                    Ok((p, _, _)) => match p.subject.as_deref() {
                        Some(s) if s != "anonymous" && p.sub_scope.is_none() => {
                            assert_eq!(
                                class.as_ref().map(|v| v.subject.as_str()),
                                Some(s),
                                "{what}: the chain authenticated {s}"
                            );
                        }
                        _ => assert!(
                            class.is_none(),
                            "{what}: the chain saw an anonymous or confined caller, the classifier gave {:?}",
                            who(&class)
                        ),
                    },
                    Err(_) if rec && is_delegated_without_grant_check(&st, &h) => {
                        let c = crate::edge_auth::bearer_token(&h)
                            .and_then(|t| {
                                crate::auth::verified_delegated_claims(t, SECRET, crate::store::now_unix(), None)
                            })
                            .expect("a verified delegated token");
                        assert_eq!(
                            who(&class),
                            Some((c.sub.expect("sub"), c.act_sub)),
                            "{what}: the documented divergence is the token's own subject and actor"
                        );
                        divergences += 1;
                    }
                    Err(_) => {
                        assert!(class.is_none(), "{what}: the chain refused, the classifier gave {:?}", who(&class))
                    }
                }
            }
        }
    }
    assert!(checked > 100, "the matrix ran ({checked} cells)");
    assert!(divergences >= 1, "the delegated-token divergence is observed, not assumed");
}

/// The classifier is silent and never routes through the chain: it must not record an auth decision
/// or a span field, which would double the chain's one line per request.
#[test]
fn p1_the_classifier_functions_never_touch_the_chain_or_log() {
    let src = include_str!("../edge_auth.rs");
    let lines: Vec<&str> = src.lines().collect();
    let forbidden = [
        "authenticate_request",
        "authenticate_in_span",
        "reserve_subject",
        "record_auth",
        "tracing::",
        ".store",
        ".verify(",
        "jwk_for_kid(",
    ];
    let mut found = 0;
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        let t = t.strip_prefix("pub(crate) ").or_else(|| t.strip_prefix("pub ")).unwrap_or(t);
        let t = t.strip_prefix("async ").unwrap_or(t);
        if !t.starts_with("fn budget_class") {
            continue;
        }
        found += 1;
        let indent = &line[..line.len() - line.trim_start().len()];
        let close = format!("{indent}}}");
        let end = lines[i..].iter().position(|l| *l == close).map_or(lines.len(), |p| i + p + 1);
        for l in &lines[i..end] {
            let code = l.split("//").next().unwrap_or("");
            for f in forbidden {
                assert!(!code.contains(f), "line {} of edge_auth.rs: a classifier function names `{f}`: {l}", i + 1);
            }
        }
    }
    assert!(found >= 1, "edge_auth.rs defines no `fn budget_class*`");
}

/// A delegated token the chain accepts (a live grant) classifies as the chain's principal: the grantor
/// as subject and the client as actor, field for field.
#[tokio::test(flavor = "multi_thread")]
async fn k11_a_delegated_token_the_chain_accepts_classifies_as_the_same_subject_and_actor() {
    use crate::tests::grants_exchange_tests::{xchg, ACCESS_TYPE};
    use crate::tests::grants_tests::{create, state_on};
    let st = state_on(Arc::new(MemStore::new()));
    let g = create(&st, &token("ops"), "bob", json!({"read_only": true})).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let x = xchg(&st, &id, &token("bob"), ACCESS_TYPE).await;
    assert_eq!(x.status, axum::http::StatusCode::OK, "exchange: {}", x.text);
    let h = bearer(x.json["access_token"].as_str().expect("access_token"));
    let (chain, class) = crate::with_delegation_recognised(true, async {
        (crate::authenticate_request_inner(&st, &h).await, crate::edge_auth::budget_class(&st, &h).await)
    })
    .await;
    let (p, _, deleg) = chain.unwrap_or_else(|_| panic!("the chain accepts the token"));
    let deleg = deleg.expect("a delegation");
    assert_eq!(who(&class), Some((p.subject.expect("subject"), Some(deleg.actor))));
}

/// HMAC checks `f` makes. The runtime must be single-threaded: the counter is this thread's.
async fn hmacs<T>(f: impl std::future::Future<Output = T>) -> (T, u32) {
    let count = || crate::auth::HMAC_CHECKS.with(|c| c.get());
    let before = count();
    let out = f.await;
    (out, count() - before)
}

/// The chain and the classifier each check an HS256 signature once, whatever the token turns out to be.
#[tokio::test]
async fn v1_one_pass_checks_an_hs256_signature_once() {
    let st = state(Cfg::default());
    let sub_token = json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "ws/1", "exp": FAR});
    let (alice, bob) = (hs(json!({"sub": "alice", "exp": FAR})), hs(json!({"sub": "bob", "exp": FAR})));
    // Alice's payload under the signature of bob's token.
    let forged = format!("{}.{}", alice.rsplit_once('.').unwrap().0, bob.rsplit_once('.').unwrap().1);
    for (name, tok) in [
        ("ordinary", token("alice")),
        ("sub-token", hs(sub_token)),
        ("delegated", delegated("alice", "client:abc", FAR)),
        ("expired", hs(json!({"sub": "alice", "exp": 1000}))),
        ("forged", forged),
    ] {
        let h = bearer(&tok);
        for recognised in [false, true] {
            let chain = crate::with_delegation_recognised(recognised, crate::authenticate_request_inner(&st, &h));
            assert_eq!(hmacs(chain).await.1, 1, "the chain: {name}, recognised={recognised}");
            assert_eq!(
                hmacs(classify(&st, recognised, &h)).await.1,
                1,
                "the classifier: {name}, recognised={recognised}"
            );
        }
    }
}

/// Signed payloads at the edges of the claims parser and of the audience order, each with the answer of the chain:
/// the subject, whether it is confined, or the refusal's detail.
#[tokio::test]
async fn v2_odd_signed_payloads_keep_their_answers() {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use hmac::{Hmac, KeyInit as _, Mac as _};
    let sign = |payload: &str| {
        let input = format!("{}.{}", URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256"}"#), URL_SAFE_NO_PAD.encode(payload));
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(SECRET).unwrap();
        mac.update(input.as_bytes());
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
    };
    const BAD: &str = "invalid bearer token: bad claims";
    const NOT_HERE: &str = "invalid bearer token: delegated tokens are not accepted by this server";
    const NO_GRANT: &str = "invalid bearer token: the delegation is not valid";
    let both = r#""aud":["restact-delegated","restact-subtoken"],"prefix":"ws/1","act":{"sub":"c"},"grant":"g-none""#;
    assert!(both.contains(crate::auth::DELEGATED_AUD) && both.contains(crate::auth::SUBTOKEN_AUD));
    let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
    let st = state(Cfg::default());
    type Answer = Result<(&'static str, bool), &'static str>;
    let rows: Vec<(&str, String, Answer, Answer)> = vec![
        ("a repeated sub", format!(r#"{{"sub":"alice","sub":"bob","exp":{FAR}}}"#), Err(BAD), Err(BAD)),
        (
            "a repeated other member",
            format!(r#"{{"sub":"alice","x":"1","x":"2","exp":{FAR}}}"#),
            Ok(("alice", false)),
            Ok(("alice", false)),
        ),
        (
            "a deep other member",
            format!(r#"{{"sub":"alice","x":{deep},"exp":{FAR}}}"#),
            Ok(("alice", false)),
            Ok(("alice", false)),
        ),
        ("a fractional exp", r#"{"sub":"alice","exp":9999999999.5}"#.to_string(), Err(BAD), Err(BAD)),
        ("a text exp", r#"{"sub":"alice","exp":"9999999999"}"#.to_string(), Err(BAD), Err(BAD)),
        (
            "a raw-value sub",
            format!(r#"{{"sub":{{"$serde_json::private::RawValue":"\"alice\""}},"exp":{FAR}}}"#),
            Err(BAD),
            Err(BAD),
        ),
        ("both audiences", format!(r#"{{"sub":"alice",{both},"exp":{FAR}}}"#), Ok(("alice", true)), Err(NO_GRANT)),
        (
            "the delegated audience",
            format!(r#"{{"sub":"alice","aud":"{}","exp":{FAR}}}"#, crate::auth::DELEGATED_AUD),
            Err(NOT_HERE),
            Err(NO_GRANT),
        ),
    ];
    for (name, payload, unrecognised, recognised) in rows {
        let h = bearer(&sign(&payload));
        for (rec, want) in [(false, unrecognised), (true, recognised)] {
            let got = crate::with_delegation_recognised(rec, crate::authenticate_request_inner(&st, &h)).await;
            match (got, want) {
                (Ok((p, mechanism, d)), Ok((sub, confined))) => {
                    assert_eq!(
                        (p.subject.as_deref(), p.sub_scope.is_some()),
                        (Some(sub), confined),
                        "{name}, recognised={rec}"
                    );
                    assert!(mechanism == Some("hs256") && d.is_none(), "{name}, recognised={rec}");
                    let x = (name == "a repeated other member").then_some("2");
                    assert_eq!(p.claims.get("x").map(String::as_str), x, "{name}, recognised={rec}: the claim `x`");
                }
                (Err(resp), Err(detail)) => {
                    assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED, "{name}, recognised={rec}");
                    let body = axum::body::to_bytes(resp.into_body(), 65_536).await.unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(body["detail"], detail, "{name}, recognised={rec}");
                }
                (got, _) => panic!("{name}, recognised={rec}: accepted={}", got.is_ok()),
            }
        }
    }
}

/// A token that names both audiences counts as the delegated token it is where delegation is recognised, and as a
/// confined, so anonymous, one elsewhere.
#[tokio::test]
async fn v3_a_token_with_both_audiences_classifies_as_the_chain_reads_it() {
    let st = state(Cfg::default());
    let aud = [crate::auth::SUBTOKEN_AUD, crate::auth::DELEGATED_AUD];
    let h = bearer(&hs(
        json!({"sub": "alice", "aud": aud, "prefix": "ws/1", "act": {"sub": "c"}, "grant": "g-none", "exp": FAR}),
    ));
    assert_eq!(who(&classify(&st, true, &h).await), Some(("alice".to_string(), Some("c".to_string()))));
    assert!(classify(&st, false, &h).await.is_none());
}
