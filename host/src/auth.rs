//! Authentication: bearer-JWT → principal (ADR-0017).
//!
//! Validates an `Authorization: Bearer <jwt>` token as HS256 against a
//! configured shared secret. The verifier ALWAYS checks HS256 and never trusts
//! the token header's `alg` (no alg-confusion / `none` bypass). With no secret
//! configured the host is anonymous-only. RS256/JWKS is a later extension
//! behind this same `authenticate()` seam.

use std::collections::BTreeMap;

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
    // (scope:/role:/claim:) used by per-property ACLs (ADR-0007/ADR-0020).
    pub scopes: Vec<String>,
    pub roles: Vec<String>,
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
        claims: extra,
    })
}

/// Flatten the JWT payload's scalar members (string/number/bool) into a
/// `name → string` map for `claim:<k>=<v>` matching. Arrays/objects are skipped
/// (the typed `scope`/`roles` claims are handled separately).
fn scalar_claims(payload: &[u8]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(payload) {
        for (k, v) in map {
            let s = match v {
                serde_json::Value::String(s) => s,
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                _ => continue,
            };
            out.insert(k, s);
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
    fn scopes_roles_and_scalar_claims_are_extracted() {
        let t = hs256(
            r#"{"sub":"bob","exp":9999999999,"scope":"read write","roles":["editor","admin"],"dept":"eng","level":7,"active":true}"#,
        );
        let p = authenticate(Some(&t), Some(SECRET), 1000).unwrap();
        assert_eq!(p.scopes, vec!["read".to_string(), "write".to_string()]);
        assert_eq!(p.roles, vec!["editor".to_string(), "admin".to_string()]);
        // scalar claims flattened to strings for claim:<k>=<v> matching
        assert_eq!(p.claims.get("dept").map(String::as_str), Some("eng"));
        assert_eq!(p.claims.get("level").map(String::as_str), Some("7"));
        assert_eq!(p.claims.get("active").map(String::as_str), Some("true"));
    }
}
