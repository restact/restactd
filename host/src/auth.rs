//! Authentication: forwarded-identity / bearer-JWT → principal (ADR-0017, ADR-0026).
//!
//! An ordered identity chain produces the `Principal`: first a **trusted
//! forwarded-identity header** set by a perimeter proxy (Phase 1, no crypto —
//! `principal_from_trusted_headers`, ADR-0026), then a **cryptographically-
//! verified OIDC/JWKS bearer JWT** (Phase 2, RS256/ES256 — see `oidc.rs`), then
//! an `Authorization: Bearer <jwt>` token validated as HS256 against a configured
//! shared secret (`authenticate`). The HS256 verifier ALWAYS checks HS256 and
//! never trusts the token header's `alg` (no alg-confusion / `none` bypass). With
//! none of these sources the host is anonymous-only. The forwarded header is
//! trusted at face value *because the deployment guarantees restact is only
//! reachable through that proxy*; the OIDC path (`oidc.rs`) needs no such
//! assumption and supersedes it for production.

use std::collections::BTreeMap;

use axum::http::HeaderMap;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// The authenticated caller. An anonymous principal has no subject.
#[derive(Clone, Debug, Default)]
pub struct Principal {
    pub subject: Option<String>,
    // Populated from the token; consumed by the canonical subject matchers
    // (scope:/role:/group:/claim:) used by verb policy (ADR-0007) and per-property
    // ACLs (ADR-0020).
    pub scopes: Vec<String>,
    pub roles: Vec<String>,
    /// Groups the caller belongs to (`groups` claim / trusted groups header), for
    /// the `group:<g>` matcher. A multi-valued claim, so it gets its own field
    /// rather than the scalar `claims` map.
    pub groups: Vec<String>,
    /// Other scalar token claims (string/number/bool), for `claim:<k>=<v>`.
    pub claims: BTreeMap<String, String>,
}

impl Principal {
    pub fn anonymous() -> Self {
        Self::default()
    }
    pub fn is_anonymous(&self) -> bool {
        self.subject.is_none()
    }
    /// Display label for logs / provenance.
    pub fn label(&self) -> &str {
        self.subject.as_deref().unwrap_or("anonymous")
    }
}

/// Names of the request headers a trusted perimeter proxy uses to forward an
/// already-authenticated identity (Phase 1, no crypto; ADR-0026). Presence of
/// `subject_header` is the enable switch — with it unset the feature is off and
/// `principal_from_trusted_headers` always yields `None`.
#[derive(Clone, Debug, Default)]
pub struct TrustedHeaders {
    /// Header carrying the subject (e.g. an email or user id) → `Principal.subject`.
    pub subject_header: Option<String>,
    /// Optional header with comma/whitespace-separated roles → `Principal.roles`.
    pub roles_header: Option<String>,
    /// Optional header with whitespace-separated scopes → `Principal.scopes`.
    pub scopes_header: Option<String>,
    /// Optional header with comma/whitespace-separated groups → `Principal.groups`.
    pub groups_header: Option<String>,
}

/// Build a `Principal` from a trusted proxy's forwarded-identity headers, taking
/// the values at face value (Phase 1, no signature; ADR-0026). Returns `None` —
/// so the caller falls through to the bearer path — when the feature is off, or
/// when the configured subject header is absent or empty on this request (e.g. a
/// service-token request that should authenticate via bearer instead). This NEVER
/// returns an anonymous principal: a `Some` always carries a subject.
pub fn principal_from_trusted_headers(
    headers: &HeaderMap,
    cfg: &TrustedHeaders,
) -> Option<Principal> {
    // Off unless the operator configured a subject header.
    let subject_header = cfg.subject_header.as_deref()?;
    // Absent / non-UTF-8 / empty → fall through to the bearer path.
    let subject = headers
        .get(subject_header)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    // Roles: comma- and/or whitespace-separated (proxies differ); drop empties.
    let roles = cfg
        .roles_header
        .as_deref()
        .and_then(|name| headers.get(name))
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(|c: char| c == ',' || c.is_whitespace())
                .filter(|t| !t.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    // Scopes: whitespace-separated, mirroring the `scope` claim split below.
    let scopes = cfg
        .scopes_header
        .as_deref()
        .and_then(|name| headers.get(name))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split_whitespace().map(String::from).collect())
        .unwrap_or_default();
    // Groups: comma- and/or whitespace-separated, mirroring roles.
    let groups = cfg
        .groups_header
        .as_deref()
        .and_then(|name| headers.get(name))
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(|c: char| c == ',' || c.is_whitespace())
                .filter(|t| !t.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    Some(Principal { subject: Some(subject), scopes, roles, groups, claims: BTreeMap::new() })
}

#[derive(Debug)]
pub enum AuthError {
    InvalidToken(String),
}

#[derive(Deserialize)]
struct Claims {
    sub: Option<String>,
    exp: Option<u64>,
    scope: Option<String>,
    roles: Option<Vec<String>>,
    groups: Option<Vec<String>>,
}

/// Authenticate a request. `bearer` is the token after "Bearer "; `secret` is
/// the configured HS256 key (or `None` → anonymous-only). `now` is the current
/// Unix time, for expiry. No token → anonymous; a token with no configured
/// secret, or an invalid/expired token → `AuthError` (401 at the HTTP layer).
pub fn authenticate(
    bearer: Option<&str>,
    secret: Option<&[u8]>,
    now: u64,
) -> Result<Principal, AuthError> {
    let token = match bearer {
        Some(t) if !t.trim().is_empty() => t.trim(),
        _ => return Ok(Principal::anonymous()),
    };
    let secret = secret.ok_or_else(|| AuthError::InvalidToken("no issuer configured".into()))?;
    let (claims, extra) = verify_hs256(token, secret, now)?;
    Ok(Principal {
        subject: claims.sub,
        scopes: claims
            .scope
            .map(|s| s.split_whitespace().map(String::from).collect())
            .unwrap_or_default(),
        roles: claims.roles.unwrap_or_default(),
        groups: claims.groups.unwrap_or_default(),
        claims: extra,
    })
}

/// Flatten the JWT payload's scalar members (string/number/bool) into a
/// `name → string` map for `claim:<k>=<v>` matching. Arrays/objects are skipped
/// (the typed `scope`/`roles` claims are handled separately).
fn scalar_claims(payload: &[u8]) -> BTreeMap<String, String> {
    match serde_json::from_slice::<serde_json::Value>(payload) {
        Ok(v) => scalar_claims_from_value(&v),
        Err(_) => BTreeMap::new(),
    }
}

/// Flatten an already-decoded JWT payload's scalar members (string/number/bool)
/// into a `name → string` map for `claim:<k>=<v>` matching. Arrays/objects are
/// skipped. Shared by the HS256 path and the OIDC/JWKS verifier (ADR-0026
/// Phase 2), which holds the claims as a parsed `serde_json::Value`.
pub(crate) fn scalar_claims_from_value(v: &serde_json::Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let serde_json::Value::Object(map) = v {
        for (k, val) in map {
            let s = match val {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                _ => continue,
            };
            out.insert(k.clone(), s);
        }
    }
    out
}

fn verify_hs256(
    token: &str,
    secret: &[u8],
    now: u64,
) -> Result<(Claims, BTreeMap<String, String>), AuthError> {
    let bad = |m: &str| AuthError::InvalidToken(m.to_string());
    let mut parts = token.split('.');
    let (h, p, sig) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(p), Some(s), None) => (h, p, s),
        _ => return Err(bad("malformed JWT")),
    };
    // Verify the HMAC over "<header>.<payload>". We pin HS256 and ignore the
    // header's declared alg, so an RS256/`none` token simply fails here.
    let signing_input = format!("{h}.{p}");
    let sig = URL_SAFE_NO_PAD.decode(sig).map_err(|_| bad("bad signature encoding"))?;
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|_| bad("bad key"))?;
    mac.update(signing_input.as_bytes());
    mac.verify_slice(&sig).map_err(|_| bad("signature mismatch"))?;

    let payload = URL_SAFE_NO_PAD.decode(p).map_err(|_| bad("bad payload encoding"))?;
    let claims: Claims = serde_json::from_slice(&payload).map_err(|_| bad("bad claims"))?;
    if let Some(exp) = claims.exp {
        // Fail closed if the wall clock is unavailable (`now == 0`, e.g. a
        // pre-epoch system clock): we cannot prove the token is unexpired, so we
        // must not honor it rather than silently accepting an expired one (SEC-M3).
        if now == 0 {
            return Err(bad("clock unavailable; cannot verify token freshness"));
        }
        if now >= exp {
            return Err(bad("token expired"));
        }
    }
    let extra = scalar_claims(&payload);
    Ok((claims, extra))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"test-secret-key";

    /// Mint an HS256 token over the given header + payload JSON with `secret`.
    fn mint(header_json: &str, payload_json: &str, secret: &[u8]) -> String {
        let h = URL_SAFE_NO_PAD.encode(header_json);
        let p = URL_SAFE_NO_PAD.encode(payload_json);
        let mut mac = HmacSha256::new_from_slice(secret).unwrap();
        mac.update(format!("{h}.{p}").as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!("{h}.{p}.{sig}")
    }

    fn hs256(payload_json: &str) -> String {
        mint(r#"{"alg":"HS256","typ":"JWT"}"#, payload_json, SECRET)
    }

    #[test]
    fn valid_token_yields_principal() {
        let t = hs256(r#"{"sub":"alice","exp":9999999999}"#);
        let p = authenticate(Some(&t), Some(SECRET), 1000).unwrap();
        assert_eq!(p.subject.as_deref(), Some("alice"));
        assert!(!p.is_anonymous());
    }

    #[test]
    fn no_token_is_anonymous() {
        let p = authenticate(None, Some(SECRET), 1000).unwrap();
        assert!(p.is_anonymous());
        assert_eq!(p.label(), "anonymous");
        // whitespace-only bearer is also anonymous
        assert!(authenticate(Some("   "), Some(SECRET), 1000).unwrap().is_anonymous());
    }

    #[test]
    fn token_without_secret_is_rejected() {
        let t = hs256(r#"{"sub":"alice"}"#);
        assert!(authenticate(Some(&t), None, 1000).is_err());
    }

    #[test]
    fn expired_token_rejected() {
        let t = hs256(r#"{"sub":"alice","exp":100}"#);
        assert!(verify_hs256(&t, SECRET, 200).is_err());
        // still valid one second before expiry
        assert!(verify_hs256(&t, SECRET, 99).is_ok());
    }

    #[test]
    fn clock_zero_does_not_resurrect_expired_token() {
        // SEC-M3 regression: with the wall clock unavailable (now == 0) an
        // expired token must NOT validate.
        let t = hs256(r#"{"sub":"alice","exp":100}"#);
        assert!(verify_hs256(&t, SECRET, 0).is_err());
    }

    #[test]
    fn alg_none_and_unsigned_rejected() {
        // alg is ignored; the signature is what matters. An alg:none token with
        // an empty / garbage signature must fail HMAC verification.
        let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let p = URL_SAFE_NO_PAD.encode(r#"{"sub":"attacker","exp":9999999999}"#);
        let none_token = format!("{h}.{p}.");
        assert!(verify_hs256(&none_token, SECRET, 1000).is_err());
        let garbage_sig = format!("{h}.{p}.{}", URL_SAFE_NO_PAD.encode("garbage"));
        assert!(verify_hs256(&garbage_sig, SECRET, 1000).is_err());
    }

    #[test]
    fn wrong_secret_rejected() {
        let t = hs256(r#"{"sub":"alice","exp":9999999999}"#);
        assert!(verify_hs256(&t, b"different-secret", 1000).is_err());
    }

    #[test]
    fn wrong_segment_count_rejected() {
        assert!(verify_hs256("a.b", SECRET, 1000).is_err());
        assert!(verify_hs256("a.b.c.d", SECRET, 1000).is_err());
        assert!(verify_hs256("nodots", SECRET, 1000).is_err());
    }

    #[test]
    fn scopes_roles_groups_and_scalar_claims_are_extracted() {
        let t = hs256(
            r#"{"sub":"bob","exp":9999999999,"scope":"read write","roles":["editor","admin"],"groups":["eng","oncall"],"dept":"eng","level":7,"active":true}"#,
        );
        let p = authenticate(Some(&t), Some(SECRET), 1000).unwrap();
        assert_eq!(p.scopes, vec!["read".to_string(), "write".to_string()]);
        assert_eq!(p.roles, vec!["editor".to_string(), "admin".to_string()]);
        assert_eq!(p.groups, vec!["eng".to_string(), "oncall".to_string()]);
        // scalar claims flattened to strings for claim:<k>=<v> matching
        assert_eq!(p.claims.get("dept").map(String::as_str), Some("eng"));
        assert_eq!(p.claims.get("level").map(String::as_str), Some("7"));
        assert_eq!(p.claims.get("active").map(String::as_str), Some("true"));
    }

    // ---- trusted forwarded-identity headers (Phase 1, ADR-0026) -------------

    /// A config that trusts the given subject header (roles/scopes optional).
    fn trusted(subject: &str) -> TrustedHeaders {
        TrustedHeaders { subject_header: Some(subject.into()), ..Default::default() }
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn trusted_header_present_yields_principal() {
        let cfg = trusted("X-Forwarded-User");
        let h = headers(&[("X-Forwarded-User", "alice@example.com")]);
        let p = principal_from_trusted_headers(&h, &cfg).expect("principal");
        assert_eq!(p.subject.as_deref(), Some("alice@example.com"));
        assert!(!p.is_anonymous());
        assert!(p.roles.is_empty() && p.scopes.is_empty() && p.groups.is_empty() && p.claims.is_empty());
    }

    #[test]
    fn trusted_header_absent_falls_through() {
        // Configured but not sent on this request → None (caller tries bearer).
        let cfg = trusted("X-Forwarded-User");
        assert!(principal_from_trusted_headers(&headers(&[]), &cfg).is_none());
    }

    #[test]
    fn trusted_header_empty_falls_through() {
        // Present but blank / whitespace-only → None, not an empty subject.
        let cfg = trusted("X-Forwarded-User");
        assert!(principal_from_trusted_headers(&headers(&[("X-Forwarded-User", "")]), &cfg).is_none());
        assert!(principal_from_trusted_headers(&headers(&[("X-Forwarded-User", "   ")]), &cfg).is_none());
    }

    #[test]
    fn trusted_feature_off_returns_none() {
        // No subject header configured → off, even if some identity header is sent.
        let cfg = TrustedHeaders::default();
        assert!(cfg.subject_header.is_none());
        let h = headers(&[("X-Forwarded-User", "alice")]);
        assert!(principal_from_trusted_headers(&h, &cfg).is_none());
    }

    #[test]
    fn trusted_roles_and_scopes_parsed() {
        let cfg = TrustedHeaders {
            subject_header: Some("X-User".into()),
            roles_header: Some("X-Roles".into()),
            scopes_header: Some("X-Scopes".into()),
            groups_header: Some("X-Groups".into()),
        };
        let h = headers(&[
            ("X-User", "bob"),
            // mixed comma + whitespace separators, with empties to drop
            ("X-Roles", "editor, admin  viewer,"),
            ("X-Scopes", "read write"),
            ("X-Groups", "eng, oncall"),
        ]);
        let p = principal_from_trusted_headers(&h, &cfg).expect("principal");
        assert_eq!(p.subject.as_deref(), Some("bob"));
        assert_eq!(p.roles, vec!["editor".to_string(), "admin".to_string(), "viewer".to_string()]);
        assert_eq!(p.scopes, vec!["read".to_string(), "write".to_string()]);
        assert_eq!(p.groups, vec!["eng".to_string(), "oncall".to_string()]);
    }

    #[test]
    fn trusted_header_surrounding_whitespace_is_trimmed() {
        // A non-empty subject with surrounding whitespace is trimmed to the value
        // (the trim branch in the *non-empty* direction).
        let cfg = trusted("X-Forwarded-User");
        let h = headers(&[("X-Forwarded-User", "  alice  ")]);
        let p = principal_from_trusted_headers(&h, &cfg).expect("principal");
        assert_eq!(p.subject.as_deref(), Some("alice"));
    }

    #[test]
    fn trusted_header_non_utf8_falls_through() {
        // A non-UTF-8 subject header value can't decode → None (fall through to
        // bearer/anonymous), never a panic or a garbage principal. Built via
        // `from_bytes` because the `headers()` helper goes through `from_str`,
        // which would reject non-UTF-8.
        let cfg = trusted("X-Forwarded-User");
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::HeaderName::from_static("x-forwarded-user"),
            axum::http::HeaderValue::from_bytes(&[0xff, 0xfe, 0x80]).unwrap(),
        );
        assert!(principal_from_trusted_headers(&h, &cfg).is_none());
    }

    #[test]
    fn trusted_partial_config_without_subject_stays_off() {
        // Roles/scopes headers configured but NO subject header → feature off:
        // the subject header is the sole enable switch, so this yields None even
        // when role/scope headers are present on the request (it must never
        // fabricate a subject-less principal from roles alone).
        let cfg = TrustedHeaders {
            subject_header: None,
            roles_header: Some("X-Roles".into()),
            scopes_header: Some("X-Scopes".into()),
            groups_header: None,
        };
        let h = headers(&[("X-Roles", "admin"), ("X-Scopes", "read")]);
        assert!(principal_from_trusted_headers(&h, &cfg).is_none());
    }
}
