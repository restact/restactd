//! Reserved subjects from external identity sources (restact#325): a subject from OIDC or
//! the trusted identity header is refused `401` when it starts with a reserved prefix or
//! carries a colon, whitespace or a format character; HS256 is exempt from those, and a
//! control character is refused on every ordinary path. Each test runs on every store.
//!
//! The black-box halves (real binary, boot lines, both isolation modes) are in
//! `tests/adr0121_reserved_subjects.rs`; this file pins the classifier, the parsers, the
//! builder union and the per-channel behaviour in process.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::auth::{self, SubjectRefusal, SubjectRules};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::grants_exchange_tests::{xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{backends, call, token, uniq};
use crate::tests::sec_principal_tests::{
    assert_probe_refused, assert_probe_served, build, stock, trusted_x_user, Cfg, OidcKey,
};
use tracing_subscriber::layer::SubscriberExt;

const HDR: &str = "X-Forwarded-User";
const OIDC_BODY: &str = "OIDC token verification failed";

fn cfg(oidc: Option<&OidcKey>, prefixes: &'static str, allow: &'static str) -> Cfg {
    Cfg {
        oidc: oidc.map(|k| k.jwks.clone()),
        trusted: trusted_x_user(),
        reserved_prefixes: prefixes,
        external_allow: allow,
        ..Cfg::default()
    }
}

async fn oidc_refused(st: &std::sync::Arc<crate::app_state::AppState>, key: &OidcKey, sub: &str, what: &str) {
    assert_probe_refused(st, Some(&key.token(sub)), &[], &format!("{what} oidc {sub:?}")).await;
}

async fn oidc_served(st: &std::sync::Arc<crate::app_state::AppState>, key: &OidcKey, sub: &str, what: &str) {
    assert_probe_served(st, Some(&key.token(sub)), &[], sub, &format!("{what} oidc {sub:?}")).await;
}

// ---- classifier ---------------------------------------------------------------------

fn rules(prefixes: &str, allow: &str) -> SubjectRules {
    SubjectRules {
        prefixes: auth::parse_reserved_prefixes(Some(prefixes)).unwrap(),
        allow: auth::parse_external_allow(Some(allow)).unwrap(),
    }
}

fn rxs_classifier_orders_and_scopes_the_rules() {
    let r = rules("agent:", "");
    let c = |s: &str, m: &str| r.classify(s, m, true);
    assert_eq!(c("anonymous", "hs256"), Some(SubjectRefusal::Anonymous));
    assert_eq!(c("client:x", "hs256"), Some(SubjectRefusal::ClientPrefix));
    assert_eq!(r.classify("client:x", "hs256", false), None);
    assert_eq!(c("a\u{0}b", "hs256"), Some(SubjectRefusal::ControlCharacter));
    assert_eq!(c("agent:x", "oidc"), Some(SubjectRefusal::ReservedPrefix));
    assert_eq!(c("a\u{200B}b", "oidc"), Some(SubjectRefusal::FormatCharacter));
    assert_eq!(c("a:b", "trusted-header"), Some(SubjectRefusal::Colon));
    assert_eq!(c("a\u{FF1A}b", "oidc"), Some(SubjectRefusal::Colon));
    assert_eq!(c("a b", "oidc"), Some(SubjectRefusal::Whitespace));
    // HS256 keeps only the host rules.
    for s in ["agent:x", "a\u{200B}b", "a:b", "a b", "agent\u{FF1A}x"] {
        assert_eq!(c(s, "hs256"), None, "{s:?}");
    }
    // Exact and case-sensitive.
    for s in ["Agent:ws", "agent", "xagent:ws"] {
        assert_ne!(c(s, "oidc"), Some(SubjectRefusal::ReservedPrefix), "{s:?}");
    }
    // Every control character, tab included, whatever the mechanism.
    for s in ["a\tb", "a\nb", "a\u{7F}b", "a\u{85}b"] {
        assert_eq!(c(s, "oidc"), Some(SubjectRefusal::ControlCharacter), "{s:?}");
        assert_eq!(c(s, "hs256"), Some(SubjectRefusal::ControlCharacter), "{s:?}");
    }
    // The format-character table covers the ADR's samples.
    for s in ["a\u{200D}b", "a\u{202E}b", "\u{FEFF}a", "a\u{AD}b", "a\u{E0041}b"] {
        assert_eq!(c(s, "oidc"), Some(SubjectRefusal::FormatCharacter), "{s:?}");
    }
    // Relaxations never lower the floor, the format rule or the control rule.
    let relaxed = rules("agent:", "colon,whitespace");
    assert_eq!(relaxed.classify("agent:x", "oidc", true), Some(SubjectRefusal::ReservedPrefix));
    assert_eq!(relaxed.classify("a\u{200B}b", "oidc", true), Some(SubjectRefusal::FormatCharacter));
    assert_eq!(relaxed.classify("a b:c", "oidc", true), None);
}

// ---- parsers -------------------------------------------------------------------------

fn rxs_parse_prefixes() {
    assert_eq!(auth::parse_reserved_prefixes(Some("agent:, svc-")).unwrap(), ["agent:", "svc-"]);
    for blank in [None, Some(""), Some(" , ")] {
        assert!(auth::parse_reserved_prefixes(blank).unwrap().is_empty());
    }
    let e = auth::parse_reserved_prefixes(Some("agent :x")).unwrap_err();
    assert!(e.contains("agent :x"), "{e}");
    let e = auth::parse_reserved_prefixes(Some("ag\u{1}ent:")).unwrap_err();
    assert!(e.contains("ag"), "{e}");
}

fn rxs_parse_allow() {
    for (raw, colon, ws) in [
        ("colon", true, false),
        ("whitespace", false, true),
        ("colon,whitespace", true, true),
        (" colon , whitespace ", true, true),
        ("", false, false),
    ] {
        let a = auth::parse_external_allow(Some(raw)).unwrap();
        assert_eq!((a.colon, a.whitespace), (colon, ws), "{raw:?}");
    }
    assert_eq!(auth::parse_external_allow(None).unwrap(), auth::ExternalAllow::default());
    for bad in ["colons", "control", "format", "prefix", "*"] {
        let e = auth::parse_external_allow(Some(bad)).unwrap_err();
        assert!(e.contains(bad), "{e}");
    }
}

fn rxs_builder_and_env_union() {
    let env = auth::parse_reserved_prefixes(Some("svc-")).unwrap();
    let all = auth::merge_reserved_prefixes(&["agent:".to_string()], env).unwrap();
    let r = SubjectRules { prefixes: all, allow: Default::default() };
    for s in ["agent:x", "svc-x"] {
        assert_eq!(r.classify(s, "oidc", false), Some(SubjectRefusal::ReservedPrefix), "{s}");
    }
    assert!(auth::merge_reserved_prefixes(&[String::new()], vec![]).is_err());
    assert!(auth::merge_reserved_prefixes(&["a b".to_string()], vec![]).is_err());
}

fn rxs_boot_line_states_the_rules() {
    let on = rules("agent:", "").boot_line(true).unwrap();
    assert!(on.contains("agent:") && on.contains("colon rule on") && on.contains("whitespace rule on"), "{on}");
    let relaxed = rules("agent:", "colon").boot_line(true).unwrap();
    assert!(relaxed.contains("colon rule relaxed") && relaxed.contains("whitespace rule on"), "{relaxed}");
    assert!(rules("agent:", "").boot_line(false).unwrap().contains("inactive"));
    // A host that never uses the feature prints nothing.
    assert!(rules("", "").boot_line(false).is_none());
}

fn rxs_log_text_names_mechanism_and_class_only() {
    let l = SubjectRules::refusal_log("oidc", SubjectRefusal::ReservedPrefix);
    assert!(
        l.contains("oidc") && l.contains("reserved-prefix") && !l.contains("RESTACT_EXTERNAL_SUBJECT_ALLOW"),
        "{l}"
    );
    let l = SubjectRules::refusal_log("trusted-header", SubjectRefusal::Colon);
    assert!(l.contains("colon") && l.contains("RESTACT_EXTERNAL_SUBJECT_ALLOW"), "{l}");
    let l = SubjectRules::refusal_log("oidc", SubjectRefusal::FormatCharacter);
    assert!(l.contains("format-character") && !l.contains("RESTACT_EXTERNAL_SUBJECT_ALLOW"), "{l}");
}

// ---- per-path behaviour --------------------------------------------------------------

async fn rxs_oidc_reserved_prefix_and_colon_are_refused() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), cfg(Some(&key), "agent:", "colon"));
        oidc_refused(&st, &key, "agent:ws:slug", n).await;
        oidc_served(&st, &key, "repo:o/r:x", n).await;
        let st = build(b.store.clone(), cfg(Some(&key), "", ""));
        oidc_refused(&st, &key, "agent:ws:slug", n).await;
        oidc_served(&st, &key, "alice@example.com", n).await;
    }
}

async fn rxs_trusted_header_reserved_prefix_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), cfg(None, "agent:", "colon"));
        for v in ["agent:ws:slug", "  agent:ws:slug  "] {
            assert_probe_refused(&st, None, &[(HDR, v)], &format!("[{n}] header {v:?}")).await;
        }
        assert_probe_served(&st, None, &[(HDR, "repo:o/r:x")], "repo:o/r:x", &format!("[{n}] colon allowed")).await;
        assert_probe_refused(&st, None, &[(HDR, "alice\tsmith")], &format!("[{n}] tab")).await;
    }
}

async fn rxs_hs256_keeps_only_the_control_rule() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), cfg(None, "agent:", ""));
        for s in ["agent:ws:slug", "al\u{200B}ice", "agent\u{FF1A}x", "alice smith"] {
            assert_probe_served(&st, Some(&token(s)), &[], s, &format!("[{n}] hs256 {s:?}")).await;
        }
        assert_probe_refused(&st, Some(&token("al\u{0}ice")), &[], &format!("[{n}] hs256 NUL")).await;
        let r = stock(&st, "GET", "/act/tokens/grants", Some(&token("al\u{0}ice")), &[], None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
        let mut bad_sig = token("alice");
        let last = bad_sig.pop().unwrap();
        bad_sig.push(if last == 'A' { 'E' } else { 'A' });
        let forged = stock(&st, "GET", "/act/tokens/grants", Some(&bad_sig), &[], None).await;
        assert_eq!(r.text, forged.text, "[{n}] the control-character refusal differs from a forged token");
    }
}

async fn rxs_hs256_served_beside_oidc_and_as_sub_token() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), cfg(Some(&key), "agent:", ""));
        assert_probe_served(&st, Some(&token("agent:ws:slug")), &[], "agent:ws:slug", &format!("[{n}] beside oidc"))
            .await;
        let now = crate::store::now_unix();
        let sub = crate::auth::mint_hs256(
            &json!({"sub": "agent:ws:slug", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "rxs/", "exp": now + 600}),
            crate::tests::grants_tests::SECRET,
        );
        let made = stock(&st, "PUT", "/act/rxs/x", Some(&token("agent:ws:slug")), &[], Some(json!({"k": "v"}))).await;
        assert_eq!(made.status, StatusCode::CREATED, "[{n}] hs256 create: {}", made.text);
        let r = stock(&st, "GET", "/act/rxs/x", Some(&sub), &[], None).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] sub-token read: {}", r.text);
    }
}

async fn rxs_character_rules_and_their_opt_outs() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let strict = build(b.store.clone(), cfg(Some(&key), "", ""));
        let wl = build(b.store.clone(), cfg(Some(&key), "", "whitespace"));
        let col = build(b.store.clone(), cfg(Some(&key), "", "colon"));
        for s in ["repo:o/r:ref:refs/heads/main", "agent\u{FF1A}ws", "repo\u{FF1A}x"] {
            oidc_refused(&strict, &key, s, n).await;
            oidc_served(&col, &key, s, n).await;
        }
        oidc_refused(&strict, &key, "alice smith", n).await;
        oidc_served(&wl, &key, "alice smith", n).await;
        assert_probe_refused(&strict, None, &[(HDR, "alice smith")], &format!("[{n}] header ws")).await;
        assert_probe_served(&wl, None, &[(HDR, "alice smith")], "alice smith", &format!("[{n}] header ws allowed"))
            .await;
        // Never relaxed.
        let all = build(b.store.clone(), cfg(Some(&key), "", "colon,whitespace"));
        for s in [
            "al\u{0}ice",
            "al\nice",
            "al\tice",
            "al\u{7F}ice",
            "al\u{85}ice",
            "al\u{200B}ice",
            "al\u{200D}ice",
            "al\u{202E}ice",
            "\u{FEFF}alice",
            "al\u{AD}ice",
            "al\u{E0041}ice",
        ] {
            oidc_refused(&all, &key, s, n).await;
        }
        // Prefix matching is exact and case-sensitive.
        let pre = build(b.store.clone(), cfg(Some(&key), "agent:", "colon"));
        for s in ["Agent:ws", "agent", "xagent:ws"] {
            oidc_served(&pre, &key, s, n).await;
        }
        oidc_refused(&pre, &key, "agent:", n).await;
    }
}

async fn rxs_refusal_bodies_are_byte_identical_and_name_nothing() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), cfg(Some(&key), "agent:", ""));
        let mut damaged = key.token("alice@example.com");
        let last = damaged.pop().unwrap();
        damaged.push(if last == 'A' { 'E' } else { 'A' });
        let base = stock(&st, "GET", "/act/tokens/grants", Some(&damaged), &[], None).await;
        for s in ["agent:ws:slug", "repo:o/r:x", "alice smith", "al\u{200B}ice"] {
            let r = stock(&st, "GET", "/act/tokens/grants", Some(&key.token(s)), &[], None).await;
            assert_eq!(r.text, base.text, "[{n}] {s:?}");
            assert!(r.text.contains(OIDC_BODY));
        }
        for v in ["agent:ws:slug", "repo:o/r:x", "alice smith"] {
            let r = stock(&st, "GET", "/act/tokens/grants", None, &[(HDR, v)], None).await;
            assert_eq!(r.status, StatusCode::UNAUTHORIZED);
            assert!(r.text.contains("the credential is not accepted"), "[{n}] {}", r.text);
            for leak in ["reserved", "prefix", "colon", "whitespace", "agent"] {
                assert!(!r.text.to_lowercase().contains(leak), "[{n}] body leaks {leak}: {}", r.text);
            }
        }
    }
}

async fn rxs_refused_write_creates_nothing() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), cfg(Some(&key), "agent:", "colon"));
        let obj = uniq("rxs");
        let put =
            stock(&st, "PUT", &format!("/act/{obj}"), Some(&key.token("agent:ws:slug")), &[], Some(json!({"k": "v"})))
                .await;
        assert_eq!(put.status, StatusCode::UNAUTHORIZED, "[{n}] {}", put.text);
        let get = stock(&st, "GET", &format!("/act/{obj}"), Some(&token("alice")), &[], None).await;
        assert_eq!(get.status, StatusCode::NOT_FOUND, "[{n}] {}", get.text);
    }
}

async fn rxs_external_rules_hold_outside_the_router_task_local() {
    use axum::http::HeaderMap;
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), cfg(Some(&key), "agent:", "colon"));
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, format!("Bearer {}", key.token("agent:ws:slug")).parse().unwrap());
        assert!(
            crate::authenticate_request_inner(&st, &h).await.is_err(),
            "[{n}] authenticated outside the task-local"
        );
    }
}

async fn rxs_delegation_off_client_subject() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let off = |allow| Cfg { off: true, ..cfg(Some(&key), "", allow) };
        let st = build(b.store.clone(), off(""));
        oidc_refused(&st, &key, "client:x", n).await;
        assert_probe_served(&st, Some(&token("client:x")), &[], "client:x", &format!("[{n}] hs256")).await;
        let st = build(b.store.clone(), off("colon"));
        oidc_served(&st, &key, "client:x", n).await;
    }
}

async fn rxs_builtin_reservations_unchanged() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), cfg(Some(&key), "", "colon,whitespace"));
        oidc_refused(&st, &key, "anonymous", n).await;
        assert_probe_refused(&st, None, &[(HDR, "anonymous")], &format!("[{n}] header")).await;
        assert_probe_refused(&st, Some(&token("anonymous")), &[], &format!("[{n}] hs256")).await;
        assert_probe_refused(&st, Some(&token("client:x")), &[], &format!("[{n}] hs256 client")).await;
    }
}

// ---- /mcp and the exchange -------------------------------------------------------------

async fn mcp_call(
    st: &std::sync::Arc<crate::app_state::AppState>,
    tok: String,
) -> (StatusCode, axum::http::HeaderMap, String, Value) {
    let r = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .body(Body::from(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_verbs", "arguments": {}}}).to_string()))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(r).await.expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, headers, text, json)
}

async fn rxs_mcp_facet_reserved_prefix() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { mcp: true, ..cfg(Some(&key), "agent:", "") });
        let (s, h, t, r) = mcp_call(&st, key.token("agent:ws:slug")).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "[{n}] {t}");
        assert!(h.contains_key(header::WWW_AUTHENTICATE), "[{n}] {h:?}");
        assert_eq!(r["restact_code"], json!("unauthorized"), "[{n}] {t}");
        let (_, _, t, ok) = mcp_call(&st, token("agent:ws:slug")).await;
        assert_eq!(ok["result"]["isError"], json!(false), "[{n}] hs256 {t}");
    }
}

async fn rxs_exchange_actor_token_reserved_prefix() {
    let key = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let mut st = crate::tests::grants_tests::state_on(b.store.clone());
        {
            let m = std::sync::Arc::get_mut(&mut st).expect("unshared state");
            let c = crate::oidc::OidcConfig {
                issuer: "https://issuer.test/".into(),
                jwks_url: "https://issuer.test/unused".into(),
                audience: "restact-test".into(),
                header: crate::oidc::OidcConfig::default_header(),
                subject_claim: crate::oidc::OidcConfig::default_subject_claim(),
                ttl_secs: crate::oidc::DEFAULT_JWKS_TTL_SECS,
                roles_claim: None,
                groups_claim: None,
            };
            let provider = std::sync::Arc::new(crate::oidc::StaticJwksProvider::from_jwks_json(&key.jwks));
            m.oidc = Some(std::sync::Arc::new(crate::oidc::OidcVerifier::new(&c, provider)));
            m.subject_rules = rules("agent:", "colon");
        }
        let alice = token(&uniq("alice"));
        let actor = "agent:ws:slug";
        let g = call(&st, "POST", "/act/tokens/grants", Some(&alice), Some(json!({"actor": actor, "read_only": true})))
            .await;
        assert_eq!(g.status, StatusCode::CREATED, "[{n}] {}", g.text);
        let gid = g.json["id"].as_str().expect("id").to_string();
        let bad = xchg(&st, &gid, &key.token(actor), ACCESS_TYPE).await;
        assert_eq!(bad.status, StatusCode::UNAUTHORIZED, "[{n}] {}", bad.text);
        assert!(bad.text.contains("invalid_grant"), "[{n}] {}", bad.text);
        // Byte-identical to a forged actor_token's refusal.
        let mut forged = key.token(actor);
        let last = forged.pop().unwrap();
        forged.push(if last == 'A' { 'E' } else { 'A' });
        let forged_r = xchg(&st, &gid, &forged, ACCESS_TYPE).await;
        assert_eq!(forged_r.status, StatusCode::UNAUTHORIZED, "[{n}] {}", forged_r.text);
        assert_eq!(bad.text, forged_r.text, "[{n}] the reserved-subject refusal differs from a forged actor_token's");
        let ok = xchg(&st, &gid, &token(actor), ACCESS_TYPE).await;
        assert_eq!(ok.status, StatusCode::OK, "[{n}] hs256 actor: {}", ok.text);
    }
}

// ---- logs ------------------------------------------------------------------------------

fn auth_warns(layer: &CaptureLayer) -> Vec<String> {
    layer
        .events()
        .iter()
        .filter(|e| e.target == crate::telemetry::facade::TARGET_AUTH)
        .filter_map(|e| e.fields.get("message").cloned())
        .collect()
}

#[tokio::test]
async fn rxs_refusal_log_names_class_not_subject() {
    let key = OidcKey::generate();
    let layer = CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    let b = backends().into_iter().next().unwrap();
    let st = build(b.store.clone(), cfg(Some(&key), "agent:", ""));
    let _ = stock(&st, "GET", "/act/tokens/grants", Some(&key.token("agent:ws:slug")), &[], None).await;
    let w = auth_warns(&layer);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(w[0].contains("oidc") && w[0].contains("reserved-prefix"), "{w:?}");
    assert!(!w[0].contains("agent:") && !w[0].contains("slug"), "{w:?}");

    let _ = stock(&st, "GET", "/act/tokens/grants", Some(&key.token("repo:o/r:x")), &[], None).await;
    let w = auth_warns(&layer);
    let last = w.last().unwrap();
    assert!(
        last.contains("colon") && last.contains("RESTACT_EXTERNAL_SUBJECT_ALLOW") && !last.contains("repo:"),
        "{w:?}"
    );

    let _ = stock(&st, "GET", "/act/tokens/grants", Some(&key.token("al\u{200B}ice")), &[], None).await;
    let w = auth_warns(&layer);
    let last = w.last().unwrap();
    assert!(last.contains("format-character") && !last.contains("RESTACT_EXTERNAL_SUBJECT_ALLOW"), "{w:?}");
}

/// The format-character table is pinned: 170 code points, with the boundaries of each range
/// in and the neighbours out. A change to the table must change this test.
fn rxs_format_character_table_is_pinned() {
    let n = (0..=0x10FFFFu32).filter_map(char::from_u32).filter(|c| crate::invisible::is_format_char(*c)).count();
    assert_eq!(n, 170);
    for (lo, hi) in
        [(0x200B, 0x200F), (0x202A, 0x202E), (0x2060, 0x2064), (0x2066, 0x206F), (0xE0020, 0xE007F), (0x13430, 0x1343F)]
    {
        assert!(
            crate::invisible::is_format_char(char::from_u32(lo).unwrap())
                && crate::invisible::is_format_char(char::from_u32(hi).unwrap()),
            "{lo:#x}..{hi:#x}"
        );
        assert!(
            !crate::invisible::is_format_char(char::from_u32(lo - 1).unwrap())
                && !crate::invisible::is_format_char(char::from_u32(hi + 1).unwrap()),
            "{lo:#x}..{hi:#x} neighbours"
        );
    }
    for s in ["a", "\u{3a}", "\u{ff1a}", "\u{a0}", "\u{2065}"] {
        assert!(!s.chars().any(crate::invisible::is_format_char), "{s:?}");
    }
}

fn rxs_builder_entry_errors_name_the_builder_method() {
    let e = auth::merge_reserved_prefixes(&[String::new()], vec![]).unwrap_err();
    assert!(e.contains("HostBuilder::reserve_subject_prefix"), "{e}");
    let e = auth::merge_reserved_prefixes(&["a b".to_string()], vec![]).unwrap_err();
    assert!(e.contains("HostBuilder::reserve_subject_prefix"), "{e}");
    let l = SubjectRules::refusal_log("oidc", SubjectRefusal::Colon);
    assert!(l.contains("an oidc credential"), "{l}");
    assert!(SubjectRules::refusal_log("trusted-header", SubjectRefusal::Colon).contains("a trusted-header credential"));
}

// ---- a subject can never be a webhook account key (ADR-0161 D20) ----------------------------------

/// The webhook account's key begins with U+0001. Every identity path refuses a control character in a
/// subject, so no credential yields a principal whose label equals a webhook account's key. A header
/// value can not even carry the byte, so the trusted-header path is pinned by the classifier it uses.
async fn no_identity_path_admits_a_subject_equal_to_a_webhook_account_key() {
    let key = crate::http_verb::webhook::account::CostAccount::webhook("alice").quota_key();
    assert!(key.starts_with('\u{1}'), "the key starts with a control character: {key:?}");
    let r = rules("", "");
    for mechanism in ["hs256", "oidc", "trusted-header"] {
        assert_eq!(
            r.classify(&key, mechanism, true),
            Some(SubjectRefusal::ControlCharacter),
            "{mechanism}: refused as a control character"
        );
        assert_eq!(
            r.classify("\u{1}", mechanism, true),
            Some(SubjectRefusal::ControlCharacter),
            "{mechanism}: the prefix byte alone"
        );
    }
    let oidc = OidcKey::generate();
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), cfg(Some(&oidc), "", ""));
        assert_probe_refused(&st, Some(&token(&key)), &[], &format!("[{n}] hs256 webhook key")).await;
        oidc_refused(&st, &oidc, &key, n).await;
        // Control: the owner's own subject, which the key embeds, is an ordinary principal.
        assert_probe_served(&st, Some(&token("alice")), &[], "alice", &format!("[{n}] hs256 alice")).await;
    }
}

#[test]
fn rxs_classifier_parsing_and_formatting_rules() {
    crate::tests::test_support::run_cases!(
        rxs_classifier_orders_and_scopes_the_rules,
        rxs_parse_prefixes,
        rxs_parse_allow,
        rxs_builder_and_env_union,
        rxs_boot_line_states_the_rules,
        rxs_log_text_names_mechanism_and_class_only,
        rxs_format_character_table_is_pinned,
        rxs_builder_entry_errors_name_the_builder_method,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rxs_oidc_trusted_header_and_hs256_rules() {
    crate::tests::test_support::run_async_cases!(
        rxs_oidc_reserved_prefix_and_colon_are_refused,
        rxs_trusted_header_reserved_prefix_is_refused,
        rxs_hs256_keeps_only_the_control_rule,
        rxs_hs256_served_beside_oidc_and_as_sub_token,
        rxs_character_rules_and_their_opt_outs,
        rxs_refusal_bodies_are_byte_identical_and_name_nothing,
        rxs_refused_write_creates_nothing,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rxs_builtin_mcp_exchange_and_webhook_rules() {
    crate::tests::test_support::run_async_cases!(
        rxs_external_rules_hold_outside_the_router_task_local,
        rxs_delegation_off_client_subject,
        rxs_builtin_reservations_unchanged,
        rxs_mcp_facet_reserved_prefix,
        rxs_exchange_actor_token_reserved_prefix,
        no_identity_path_admits_a_subject_equal_to_a_webhook_account_key,
    );
}
