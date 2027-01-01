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
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// The authenticated caller. An anonymous principal has no subject.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Principal {
    /// The authenticated subject, or `None` for an anonymous caller.
    pub subject: Option<String>,
    /// Scopes the credential carries, matched by `scope:` in verb policy (ADR-0007) and
    /// per-property ACLs (ADR-0020).
    pub scopes: Vec<String>,
    /// Roles the credential carries.
    pub roles: Vec<String>,
    /// Groups the caller belongs to (`groups` claim, or the one the operator
    /// names for OIDC / trusted groups header), for
    /// the `group:<g>` matcher. A multi-valued claim, so it gets its own field
    /// rather than the scalar `claims` map.
    pub groups: Vec<String>,
    /// Other scalar token claims (string/number/bool), for `claim:<k>=<v>`.
    pub claims: BTreeMap<String, String>,
    /// Present only for a path-scoped sub-token (ADR-0092 D1/D3). When present,
    /// this credential is CONFINED: authorization is additionally gated on the
    /// object path being within `prefix`, and only read is ever permitted (D4) —
    /// enforced by `crate::sub_tokens`, not by this module. `None` for every
    /// ordinary principal (trusted-header, OIDC, or ordinary HS256 bearer).
    pub sub_scope: Option<SubScope>,
    /// Set on the server's own seeding alone; the default everywhere else.
    pub seeding: Seeding,
}

/// Whether a principal is startup seeding, which is judged without the `$seeded` mark (ADR-0193). Only this crate can
/// make one that is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seeding(bool);

/// Path-scoped read-only confinement carried by a sub-token principal (ADR-0092
/// D1). Minted by `POST /act/tokens/sub` ([`crate::sub_tokens`]) and recognized on
/// the ordinary HS256 bearer path by [`authenticate`] when the token's `aud`
/// claim is [`SUBTOKEN_AUD`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubScope {
    /// The single path prefix this credential may read within (v1: exactly one).
    /// Matched with a plain byte `starts_with` — the SAME prefix semantics
    /// `Executor::query_objects`'s prefix-scoped listing (`store.rs`) already
    /// uses, not segment-boundary-aware; a minter wanting a segment boundary
    /// includes the trailing `/` in the prefix it requests.
    pub prefix: String,
    /// Always `true` in v1 (read-only, unconditional per ADR-0092 D2) — carried
    /// explicitly so a later write-capable version is additive, not a
    /// reinterpretation of the token.
    pub read_only: bool,
}

/// The `aud` claim value that marks an HS256 bearer JWT as a path-scoped
/// sub-token (ADR-0092 D2/D3), distinguishing it structurally from an ordinary
/// bearer at every downstream gate.
pub const SUBTOKEN_AUD: &str = "restact-subtoken";

/// The `aud` value that marks an HS256 bearer as a DELEGATED token (ADR-0109
/// D4). While a server does not advertise `delegated-tokens`, authentication
/// refuses every token carrying it, whether signed or not by this host: a host
/// that does not enforce a grant's bounds must not serve the subject on such a token.
pub const DELEGATED_AUD: &str = "restact-delegated";

impl Principal {
    /// The unauthenticated caller: no subject, scopes, roles or groups.
    pub fn anonymous() -> Self {
        Self::default()
    }
    /// Startup seeding: the anonymous principal that may rewrite what it marked.
    pub(crate) fn seeder() -> Self {
        Self { seeding: Seeding(true), ..Self::anonymous() }
    }
    /// Whether this is [`Self::seeder`].
    pub(crate) fn is_seeder(&self) -> bool {
        self.seeding.0
    }
    /// True when the caller carries no subject.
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
pub fn principal_from_trusted_headers(headers: &HeaderMap, cfg: &TrustedHeaders) -> Option<Principal> {
    // Off unless the operator configured a subject header.
    let subject_header = cfg.subject_header.as_deref()?;
    // Absent / non-UTF-8 / empty → fall through to the bearer path.
    let subject =
        headers.get(subject_header).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty())?.to_string();
    // Roles: comma- and/or whitespace-separated (proxies differ); drop empties.
    let roles = cfg
        .roles_header
        .as_deref()
        .and_then(|name| headers.get(name))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(|c: char| c == ',' || c.is_whitespace()).filter(|t| !t.is_empty()).map(String::from).collect())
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
        .map(|s| s.split(|c: char| c == ',' || c.is_whitespace()).filter(|t| !t.is_empty()).map(String::from).collect())
        .unwrap_or_default();
    Some(Principal {
        subject: Some(subject),
        scopes,
        roles,
        groups,
        claims: BTreeMap::new(),
        sub_scope: None,
        seeding: Default::default(),
    })
}

#[derive(Debug)]
pub enum AuthError {
    InvalidToken(String),
}

#[derive(Deserialize)]
struct Claims {
    sub: Option<String>,
    exp: Option<u64>,
    nbf: Option<u64>,
    scope: Option<String>,
    roles: Option<Vec<String>>,
    groups: Option<Vec<String>>,
    /// `aud` (ADR-0092 D2/D3): when a member equals [`SUBTOKEN_AUD`], this
    /// token is a path-scoped sub-token minted by `POST /act/tokens/sub`, not
    /// an ordinary bearer — routed to [`sub_token_principal`] instead of the
    /// ordinary path. RFC 7519 §4.1.3 permits `aud` to be EITHER a single
    /// string OR an array of strings; [`AudClaim`]'s deserializer accepts
    /// both (M7 fix — an `Option<String>` here previously made ANY existing
    /// array-`aud` bearer fail claims deserialization entirely, 401ing a
    /// token that was never a sub-token and never claimed to be one).
    #[serde(default)]
    aud: Option<AudClaim>,
    /// The confining path prefix (ADR-0092 D2) — present only on a sub-token.
    prefix: Option<String>,
    /// ADR-0109 D4: `act` and `grant`, read ONLY on a verified delegated token
    /// ([`DelegatedClaims`]); on any other credential they are ignored,
    /// never matchable and never recorded.
    #[serde(default)]
    act: Option<serde_json::Value>,
    #[serde(default)]
    grant: Option<serde_json::Value>,
}

/// A JWT `aud` claim: RFC 7519 §4.1.3 permits either a single string or an
/// array of strings ("StringOrURI" or an array thereof). Deserializes either
/// wire shape into a uniform membership-testable value, so an ordinary
/// bearer minted by ANY spec-compliant issuer — including one that always
/// writes `aud` as a one-element array — verifies exactly as it would with a
/// scalar `aud`.
#[derive(Debug, Default)]
struct AudClaim(Vec<String>);

impl AudClaim {
    /// Whether `want` is present among this claim's value(s) — the ONLY
    /// operation any caller needs; nothing here should ever compare `aud` as
    /// a raw string again (index 0), which would silently ignore every
    /// member past the first in the array form.
    fn contains(&self, want: &str) -> bool {
        self.0.iter().any(|a| a == want)
    }
}

impl<'de> serde::Deserialize<'de> for AudClaim {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            One(String),
            Many(Vec<String>),
        }
        Ok(match Repr::deserialize(deserializer)? {
            Repr::One(s) => AudClaim(vec![s]),
            Repr::Many(v) => AudClaim(v),
        })
    }
}

/// Authenticate a request. `bearer` is the token after "Bearer "; `secret` is
/// the configured HS256 key (or `None` → anonymous-only). `now` is the current
/// Unix time, for expiry; `max_ttl` is the lifetime cap (see [`verify_hs256`]).
/// No token → anonymous; a token with no configured secret, or an
/// invalid/expired token → `AuthError` (401 at the HTTP layer).
pub fn authenticate(
    bearer: Option<&str>,
    secret: Option<&[u8]>,
    now: u64,
    max_ttl: Option<u64>,
) -> Result<Principal, AuthError> {
    match authenticate_bearer(bearer, secret, now, max_ttl, false)? {
        VerifiedBearer::Ordinary(p) => Ok(p),
        VerifiedBearer::Delegated(_) => Err(delegated_refused()),
    }
}

/// Whom a bearer that was not refused speaks for.
#[derive(Debug)]
pub(crate) enum VerifiedBearer {
    /// An ordinary or a sub-token principal, or anonymous when there is no token.
    Ordinary(Principal),
    /// The claims to compare to the stored grant, which decides whether the token signs anybody in.
    Delegated(DelegatedClaims),
}

fn delegated_refused() -> AuthError {
    AuthError::InvalidToken("delegated tokens are not accepted by this server".into())
}

/// [`authenticate`], which also tells a delegated token apart where the router recognises one (`recognised`), so that
/// one signature check serves both questions. The audience is read only from a token that verified.
pub(crate) fn authenticate_bearer(
    bearer: Option<&str>,
    secret: Option<&[u8]>,
    now: u64,
    max_ttl: Option<u64>,
    recognised: bool,
) -> Result<VerifiedBearer, AuthError> {
    let token = match bearer {
        Some(t) if !t.trim().is_empty() => t.trim(),
        _ => return Ok(VerifiedBearer::Ordinary(Principal::anonymous())),
    };
    let secret = secret.ok_or_else(|| AuthError::InvalidToken("no issuer configured".into()))?;
    let (claims, payload) = verify_hs256(token, secret, now, max_ttl)?;
    let delegated = claims.aud.as_ref().is_some_and(|a| a.contains(DELEGATED_AUD));
    // Before the sub-token branch: a token that names both audiences is a delegated one here.
    if delegated && recognised {
        return Ok(VerifiedBearer::Delegated(DelegatedClaims::of(claims)));
    }
    // ADR-0092 D3: a validated token carrying `aud: SUBTOKEN_AUD` is a
    // path-scoped sub-token, not an ordinary bearer — build a CONFINED principal
    // instead of the full-authority one below. Checked after signature + expiry
    // verification (above), so a forged/expired claim of sub-token-ness can
    // never reach here.
    if claims.aud.as_ref().is_some_and(|a| a.contains(SUBTOKEN_AUD)) {
        return sub_token_principal(claims).map(VerifiedBearer::Ordinary);
    }
    // ADR-0109 D12: "Authentication refuses every delegated token with `401`"
    // until delegation is advertised. Checked after the signature and expiry
    // verification, like the sub-token branch, and BEFORE the ordinary
    // principal is built, so a delegated token can never be served as its
    // subject's ordinary bearer.
    if delegated {
        return Err(delegated_refused());
    }
    Ok(VerifiedBearer::Ordinary(Principal {
        subject: claims.sub,
        scopes: claims.scope.map(|s| s.split_whitespace().map(String::from).collect()).unwrap_or_default(),
        roles: claims.roles.unwrap_or_default(),
        groups: claims.groups.unwrap_or_default(),
        claims: scalar_claims(&payload),
        sub_scope: None,
        seeding: Default::default(),
    }))
}

/// Is `token` a DELEGATED token (ADR-0109 D4) whose signature and expiry verify
/// under `secret`? Only a token that verifies is classified, so an unverified
/// claim of delegation is never read (D3 step 3).
pub(crate) fn is_verified_delegated(token: &str, secret: &[u8], now: u64, max_ttl: Option<u64>) -> bool {
    verify_hs256(token.trim(), secret, now, max_ttl)
        .is_ok_and(|(c, _)| c.aud.as_ref().is_some_and(|a| a.contains(DELEGATED_AUD)))
}

/// The claims of a VERIFIED delegated token that D4 compares to the stored grant.
/// A claim that is missing or of the wrong shape is `None`, which the caller
/// treats as `401` (a token this host issued always carries all three).
#[derive(Debug)]
pub(crate) struct DelegatedClaims {
    pub(crate) sub: Option<String>,
    pub(crate) act_sub: Option<String>,
    pub(crate) grant: Option<String>,
}

impl DelegatedClaims {
    fn of(c: Claims) -> Self {
        DelegatedClaims {
            sub: c.sub,
            act_sub: c.act.as_ref().and_then(|a| a.get("sub")).and_then(|s| s.as_str()).map(String::from),
            grant: c.grant.and_then(|g| g.as_str().map(String::from)),
        }
    }
}

/// The claims [`authenticate_bearer`] gives for a delegated token, `None` for any other.
#[cfg(test)]
pub(crate) fn verified_delegated_claims(
    token: &str,
    secret: &[u8],
    now: u64,
    max_ttl: Option<u64>,
) -> Option<DelegatedClaims> {
    match authenticate_bearer(Some(token), Some(secret), now, max_ttl, true).ok()? {
        VerifiedBearer::Delegated(c) => Some(c),
        VerifiedBearer::Ordinary(_) => None,
    }
}

/// Does `token`'s payload NAME the delegated audience, signature unchecked?
/// Reading `aud` unverified is safe only because the one use is to REFUSE (D4:
/// a trusted identity header together with such a bearer is `401`).
pub(crate) fn names_delegated_aud(token: &str) -> bool {
    let Some(p) = token.trim().split('.').nth(1) else {
        return false;
    };
    let Ok(payload) = URL_SAFE_NO_PAD.decode(p) else {
        return false;
    };
    match serde_json::from_slice::<serde_json::Value>(&payload) {
        Ok(v) => aud_names_delegated(&v),
        Err(_) => false,
    }
}

/// Does a JWT claims object's `aud` (a string or an array of strings) name [`DELEGATED_AUD`]?
pub(crate) fn aud_names_delegated(claims: &serde_json::Value) -> bool {
    match claims.get("aud") {
        Some(serde_json::Value::String(s)) => s == DELEGATED_AUD,
        Some(serde_json::Value::Array(a)) => a.iter().any(|x| x.as_str() == Some(DELEGATED_AUD)),
        _ => false,
    }
}

/// Build a CONFINED [`Principal`] from a validated sub-token's claims (ADR-0092
/// D3). `prefix` MUST be present — a sub-token minted by this host always sets
/// it ([`crate::sub_tokens::mint_sub_token`]); a malformed/foreign token
/// claiming `aud: SUBTOKEN_AUD` without one is rejected (fail closed) rather
/// than silently falling through to a full-authority principal, which would
/// hand out the minting subject's UNCONFINED authority — exactly the escalation
/// this credential type exists to prevent.
///
/// Deliberately does NOT carry the minting principal's `scopes`/`roles`/
/// `groups`/other `claims` — the minted JWT asserts only `sub` (provenance) and
/// the confinement claims (D2); the sub-token's matchers for policy evaluation
/// are therefore `owner`/`sub:<id>` only. This mirrors the existing
/// runs-as-owner / server-initiated-registrant attenuation
/// (`wasm_exec::registrant_principal`, draft §Execution identity: "the owning
/// subject only — no roles, groups, scopes, or claims") and is
/// attenuation-only: a resource readable ONLY via a `role:`/`group:`/`scope:`/
/// `claim:` matcher (never `owner`/`sub:`) is unreadable through a sub-token
/// even though the minter could read it directly — narrower than "exactly the
/// minting principal's matchers", never wider.
fn sub_token_principal(claims: Claims) -> Result<Principal, AuthError> {
    let prefix = claims.prefix.ok_or_else(|| AuthError::InvalidToken("sub-token missing 'prefix' claim".into()))?;
    Ok(Principal {
        subject: claims.sub,
        scopes: Vec::new(),
        roles: Vec::new(),
        groups: Vec::new(),
        claims: BTreeMap::new(),
        // Read-only is unconditional in v1 (D2) — hardcoded here rather than
        // trusting a wire flag, since no write-capable sub-token exists to trust
        // it for.
        sub_scope: Some(SubScope { prefix, read_only: true }),
        seeding: Default::default(),
    })
}

/// Mint an HS256 JWT over `claims` with `secret` — the sole production signer
/// (ADR-0092 D2; `POST /act/tokens/sub`). The verifier side (`verify_hs256`
/// below) always checks HS256 regardless of a token's header, so minting always
/// declares it truthfully.
pub(crate) fn mint_hs256(claims: &serde_json::Value, secret: &[u8]) -> String {
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(claims.to_string());
    // HMAC-SHA256 accepts a key of ANY length (short keys are zero-padded, long
    // ones pre-hashed — RFC 2104), so this genuinely cannot fail in practice;
    // still handled without `expect`/`unwrap` (denied lints in production code
    // here) — an empty signature segment fails verification harmlessly rather
    // than panicking the request.
    let mut mac = match HmacSha256::new_from_slice(secret) {
        Ok(m) => m,
        Err(_) => return format!("{h}.{p}."),
    };
    mac.update(format!("{h}.{p}").as_bytes());
    let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{h}.{p}.{sig}")
}

/// The claim names `restactd token mint` never lets `--claim` set: the identity and time claims
/// the verifier reads into typed fields, plus the sub-token and delegation claims.
pub(crate) const MINT_RESERVED_CLAIMS: [&str; 12] =
    ["sub", "exp", "iat", "nbf", "aud", "iss", "prefix", "act", "grant", "roles", "groups", "scope"];

/// The claims `restactd token mint` signs (restact#505), built with the names the verifier reads
/// (`sub`, `exp`, `roles`, `groups`, the space-joined `scope`), so the command and
/// [`authenticate`] cannot disagree. `iat` is `now` and `exp` is `now + ttl_secs`. An `extra` pair whose name is in
/// [`MINT_RESERVED_CLAIMS`] is dropped: it never displaces an identity, time, sub-token or
/// delegation claim. Values are strings, which the verifier exposes by name to `claim:K=V`.
pub(crate) fn mint_cli_claims(
    sub: &str,
    roles: &[String],
    groups: &[String],
    scopes: &[String],
    extra: &[(String, String)],
    now: u64,
    ttl_secs: u64,
) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    for (k, v) in extra {
        if !MINT_RESERVED_CLAIMS.contains(&k.as_str()) {
            m.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
    }
    m.insert("sub".into(), serde_json::Value::String(sub.to_string()));
    m.insert("iat".into(), serde_json::json!(now));
    m.insert("exp".into(), serde_json::json!(now.saturating_add(ttl_secs)));
    if !roles.is_empty() {
        m.insert("roles".into(), serde_json::json!(roles));
    }
    if !groups.is_empty() {
        m.insert("groups".into(), serde_json::json!(groups));
    }
    if !scopes.is_empty() {
        m.insert("scope".into(), serde_json::Value::String(scopes.join(" ")));
    }
    serde_json::Value::Object(m)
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
            // ADR-0109 D4: "An `act` claim on any other credential is ignored: it
            // is not matchable and not recorded." Only the delegated principal's
            // `act` is ever read, and only into `DelegatedClaims`.
            if k == "act" {
                continue;
            }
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

#[cfg(test)]
thread_local! {
    /// Signature checks on this thread, so a test can assert how many one authentication pass costs.
    pub(crate) static HMAC_CHECKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Verify an HS256 token. Every refusal below comes after the HMAC check, so a forger
/// learns nothing beyond "signature mismatch". A token must carry `exp` (a leaked token
/// with none is a permanent credential), and with `max_ttl` set its remaining lifetime
/// `exp - now` may not exceed the cap plus the shared clock-skew leeway. The payload comes back
/// beside the claims, for the caller that needs its other members.
fn verify_hs256(token: &str, secret: &[u8], now: u64, max_ttl: Option<u64>) -> Result<(Claims, Vec<u8>), AuthError> {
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
    #[cfg(test)]
    HMAC_CHECKS.with(|c| c.set(c.get() + 1));
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|_| bad("bad key"))?;
    mac.update(signing_input.as_bytes());
    mac.verify_slice(&sig).map_err(|_| bad("signature mismatch"))?;

    let payload = URL_SAFE_NO_PAD.decode(p).map_err(|_| bad("bad payload encoding"))?;
    let claims: Claims = serde_json::from_slice(&payload).map_err(|_| bad("bad claims"))?;
    let exp = claims.exp.ok_or_else(|| bad("token missing exp"))?;
    // Fail closed if the wall clock is unavailable (`now == 0`, e.g. a
    // pre-epoch system clock): we cannot prove the token is unexpired, so we
    // must not honor it rather than silently accepting an expired one.
    if now == 0 {
        return Err(bad("clock unavailable; cannot verify token freshness"));
    }
    if now >= exp {
        return Err(bad("token expired"));
    }
    if let Some(max) = max_ttl {
        // `exp > now` here, so the subtraction cannot underflow.
        if exp - now > max.saturating_add(crate::oidc::LEEWAY_SECS) {
            return Err(bad("token lifetime exceeds the server maximum"));
        }
    }
    if claims.nbf.is_some_and(|nbf| now.saturating_add(crate::oidc::LEEWAY_SECS) < nbf) {
        return Err(bad("token not yet valid (nbf)"));
    }
    Ok((claims, payload))
}

// ---- token lifetime cap (RESTACT_JWT_MAX_TTL_SECS) -----------------------------------

pub(crate) const MAX_TTL_VAR: &str = "RESTACT_JWT_MAX_TTL_SECS";
/// The cap an unset variable means: 7 days.
pub(crate) const DEFAULT_MAX_TTL_SECS: u64 = 604_800;
/// The smallest cap that can be set: every token the host mints (sub-tokens and delegated
/// tokens at most 900 s, `token mint` 1 h by default) stays valid under any accepted cap.
pub(crate) const MIN_MAX_TTL_SECS: u64 = 3600;

/// `RESTACT_JWT_MAX_TTL_SECS`: unset is the 7-day default, `off` or `0` is no cap, a whole
/// number of seconds at or above the floor is the cap, anything else is an `Err` naming the
/// variable (the host refuses to start).
pub(crate) fn parse_max_ttl(raw: Option<&str>) -> Result<Option<u64>, String> {
    let Some(raw) = raw else { return Ok(Some(DEFAULT_MAX_TTL_SECS)) };
    let v = raw.trim();
    if v == "off" {
        return Ok(None);
    }
    if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = v.parse::<u64>() {
            if n == 0 {
                return Ok(None);
            }
            if n < MIN_MAX_TTL_SECS {
                return Err(format!(
                    "{MAX_TTL_VAR}={n} is below {MIN_MAX_TTL_SECS}, the shortest lifetime cap the host accepts; refusing to start"
                ));
            }
            return Ok(Some(n));
        }
    }
    Err(format!(
        "{MAX_TTL_VAR}='{}' is not a whole number of seconds, `0` or `off`; refusing to start",
        crate::egress::escape_field(raw)
    ))
}

// ---- subject rules (reserved external subjects, restact#325) ------------------------

/// Why a credential's subject was refused. The name is what the operator log carries
/// (never the subject, the matched prefix or a token byte).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubjectRefusal {
    /// The exact subject `anonymous`.
    Anonymous,
    /// The `client:` prefix while delegation is live.
    ClientPrefix,
    /// A control character (Unicode Cc), tab included.
    ControlCharacter,
    /// An operator- or embedder-reserved prefix (external sources only).
    ReservedPrefix,
    /// A format character (Unicode Cf) (external sources only).
    FormatCharacter,
    /// `:` or U+FF1A (external sources only, unless relaxed).
    Colon,
    /// Unicode whitespace (external sources only, unless relaxed).
    Whitespace,
    /// A name the operator's list refuses (ADR-0225).
    Refused,
}

impl SubjectRefusal {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            SubjectRefusal::Anonymous => "anonymous",
            SubjectRefusal::ClientPrefix => "client-prefix",
            SubjectRefusal::ControlCharacter => "control-character",
            SubjectRefusal::ReservedPrefix => "reserved-prefix",
            SubjectRefusal::FormatCharacter => "format-character",
            SubjectRefusal::Colon => "colon",
            SubjectRefusal::Whitespace => "whitespace",
            SubjectRefusal::Refused => "refused-subject",
        }
    }
}

/// The character rules `RESTACT_EXTERNAL_SUBJECT_ALLOW` can relax.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExternalAllow {
    pub(crate) colon: bool,
    pub(crate) whitespace: bool,
}

/// The parsed subject rules: the reserved prefixes (a floor no setting lowers) and the
/// operator's relaxations of the character rules. `Default` is the shipped posture: no
/// prefixes, colon and whitespace refused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SubjectRules {
    pub(crate) prefixes: Vec<String>,
    pub(crate) allow: ExternalAllow,
}

/// A prefix entry must be non-empty and carry no whitespace or control character.
fn check_prefix(entry: &str) -> Result<(), String> {
    if entry.is_empty() {
        return Err("a reserved subject prefix may not be empty".into());
    }
    if entry.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "reserved subject prefix '{}' contains whitespace or a control character",
            entry.escape_default()
        ));
    }
    Ok(())
}

/// Parse `RESTACT_RESERVED_SUBJECT_PREFIXES`: comma-separated, entries trimmed, empty
/// entries ignored; unset or blank adds nothing. An entry that still holds whitespace or a
/// control character is an error naming it.
pub(crate) fn parse_reserved_prefixes(raw: Option<&str>) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for entry in raw.unwrap_or("").split(',').map(str::trim).filter(|e| !e.is_empty()) {
        check_prefix(entry)?;
        if !out.iter().any(|p| p == entry) {
            out.push(entry.to_string());
        }
    }
    Ok(out)
}

/// Parse `RESTACT_EXTERNAL_SUBJECT_ALLOW`: comma-separated tokens from `colon` and
/// `whitespace`; unset or blank relaxes nothing; an unknown token is an error naming it.
pub(crate) fn parse_external_allow(raw: Option<&str>) -> Result<ExternalAllow, String> {
    let mut allow = ExternalAllow::default();
    for tok in raw.unwrap_or("").split(',').map(str::trim).filter(|t| !t.is_empty()) {
        match tok {
            "colon" => allow.colon = true,
            "whitespace" => allow.whitespace = true,
            other => {
                return Err(format!(
                    "unknown token '{}' in RESTACT_EXTERNAL_SUBJECT_ALLOW (expected colon or whitespace)",
                    other.escape_default()
                ))
            }
        }
    }
    Ok(allow)
}

/// The union `serve()` uses: the builder's entries (an empty or malformed one is an
/// error here, since an empty prefix would reserve every subject) plus the environment's.
pub(crate) fn merge_reserved_prefixes(builder: &[String], env: Vec<String>) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for p in builder {
        check_prefix(p).map_err(|e| format!("HostBuilder::reserve_subject_prefix: {e}"))?;
        if !out.contains(p) {
            out.push(p.clone());
        }
    }
    for p in env {
        check_prefix(&p)?;
        if !out.contains(&p) {
            out.push(p);
        }
    }
    Ok(out)
}

impl SubjectRules {
    /// Classify `sub` for a credential from `mechanism` (`trusted-header`, `oidc` or
    /// `hs256`). `client_reserved` is whether the `client:` prefix is reserved right now.
    /// The subject is read as stored: bytes, case-sensitively, no normalization. The order
    /// only picks which class is logged.
    pub(crate) fn classify(&self, sub: &str, mechanism: &str, client_reserved: bool) -> Option<SubjectRefusal> {
        if sub == "anonymous" {
            return Some(SubjectRefusal::Anonymous);
        }
        if client_reserved && sub.starts_with("client:") {
            return Some(SubjectRefusal::ClientPrefix);
        }
        if sub.chars().any(char::is_control) {
            return Some(SubjectRefusal::ControlCharacter);
        }
        // Read at each sign-in, so it holds from the reader's next publish.
        if crate::refused_subjects::current().contains(sub) {
            return Some(SubjectRefusal::Refused);
        }
        if mechanism == "hs256" {
            return None;
        }
        if self.prefixes.iter().any(|p| sub.starts_with(p.as_str())) {
            return Some(SubjectRefusal::ReservedPrefix);
        }
        if sub.chars().any(crate::invisible::is_format_char) {
            return Some(SubjectRefusal::FormatCharacter);
        }
        if !self.allow.colon && sub.chars().any(|c| c == ':' || c == '\u{FF1A}') {
            return Some(SubjectRefusal::Colon);
        }
        if !self.allow.whitespace && sub.chars().any(char::is_whitespace) {
            return Some(SubjectRefusal::Whitespace);
        }
        None
    }

    /// The operator-visible line for one refusal: mechanism and rule class, and for the
    /// two relaxable classes the variable that relaxes them. Never the subject.
    pub(crate) fn refusal_log(mechanism: &str, class: SubjectRefusal) -> String {
        let hint = match class {
            SubjectRefusal::Colon => " (relax with RESTACT_EXTERNAL_SUBJECT_ALLOW=colon)",
            SubjectRefusal::Whitespace => " (relax with RESTACT_EXTERNAL_SUBJECT_ALLOW=whitespace)",
            _ => "",
        };
        let article = if mechanism.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
        format!("auth: refused {article} {mechanism} credential, rule {}{hint}", class.as_str())
    }

    /// The one boot line: the reserved prefixes and which character rules are on, or that
    /// the external rules are inactive when no external source is configured. `None` when
    /// there is nothing to state (no prefix and no external source), so a host that never
    /// uses the feature prints nothing new.
    pub(crate) fn boot_line(&self, external_source: bool) -> Option<String> {
        if self.prefixes.is_empty() && !external_source {
            return None;
        }
        let prefixes = if self.prefixes.is_empty() {
            "none".to_string()
        } else {
            self.prefixes.iter().map(|p| format!("'{p}'")).collect::<Vec<_>>().join(", ")
        };
        let state = |relaxed: bool| if relaxed { "relaxed" } else { "on" };
        Some(if external_source {
            format!(
                "auth: subject rules for external sources: reserved prefixes {prefixes}; colon rule {}; whitespace rule {}",
                state(self.allow.colon),
                state(self.allow.whitespace)
            )
        } else {
            format!("auth: subject rules for external sources are inactive (no OIDC or trusted identity header); reserved prefixes {prefixes}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"test-secret-key";

    /// HS256 tokens have to verify against OTHER implementations — the smoke
    /// suites mint them with `openssl dgst -sha256 -hmac`, and real clients mint
    /// them with anything. Every other test here mints and verifies with the
    /// same `HmacSha256`, so a MAC that changed output would remain
    /// self-consistent and pass. Pin the primitive to RFC 4231's own vector so
    /// it is checked against something outside this crate.
    #[test]
    fn hmac_sha256_matches_the_rfc_4231_vector() {
        // RFC 4231 test case 2: key "Jefe", data "what do ya want for nothing?".
        let mut mac = HmacSha256::new_from_slice(b"Jefe").unwrap();
        mac.update(b"what do ya want for nothing?");
        let hex: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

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

    /// `clock_zero_refuses_a_token_with_a_valid_exp`: Every token has an `exp`, so the clock guard covers every token.
    #[test]
    fn hs256_authentication_basics_and_rejections() {
        // Valid token yields principal with no sub_scope.
        let t = hs256(r#"{"sub":"alice","exp":9999999999}"#);
        let p = authenticate(Some(&t), Some(SECRET), 1000, None).unwrap();
        assert_eq!(p.subject.as_deref(), Some("alice"));
        assert!(!p.is_anonymous());
        assert!(p.sub_scope.is_none());

        // No token or whitespace-only bearer is anonymous.
        let p = authenticate(None, Some(SECRET), 1000, None).unwrap();
        assert!(p.is_anonymous());
        assert_eq!(p.label(), "anonymous");
        // whitespace-only bearer is also anonymous
        assert!(authenticate(Some("   "), Some(SECRET), 1000, None).unwrap().is_anonymous());

        // Token without configured secret is rejected.
        assert!(authenticate(Some(&t), None, 1000, None).is_err());

        // alg:none / unsigned / garbage signature rejected.
        // alg is ignored; the signature is what matters. An alg:none token with
        // an empty / garbage signature must fail HMAC verification.
        let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(r#"{"sub":"attacker","exp":9999999999}"#);
        let none_token = format!("{h}.{payload}.");
        assert!(verify_hs256(&none_token, SECRET, 1000, None).is_err(), "alg:none empty sig");
        let garbage_sig = format!("{h}.{payload}.{}", URL_SAFE_NO_PAD.encode("garbage"));
        assert!(verify_hs256(&garbage_sig, SECRET, 1000, None).is_err(), "alg:none garbage sig");

        // Wrong secret and wrong segment counts rejected.
        assert!(verify_hs256(&t, b"different-secret", 1000, None).is_err(), "wrong secret");
        for bad in ["a.b", "a.b.c.d", "nodots"] {
            assert!(verify_hs256(bad, SECRET, 1000, None).is_err(), "bad segments: {bad}");
        }
    }

    // ---- exp is mandatory and the lifetime is capped (ADR-0176) ----------------------------

    fn refusal(r: Result<Principal, AuthError>) -> String {
        format!("{:?}", r.expect_err("token must be refused"))
    }

    /// `expired_token_rejected`: still valid one second before expiry
    #[test]
    fn hs256_expiry_and_nbf_leeway() {
        // With the wall clock unavailable (now == 0) an
        // expired token must NOT validate.
        let t = hs256(r#"{"sub":"alice","exp":100}"#);
        assert!(verify_hs256(&t, SECRET, 200, None).is_err(), "expired");
        assert!(verify_hs256(&t, SECRET, 99, None).is_ok(), "1s before expiry");

        let at = |nbf: &str| hs256(&format!(r#"{{"sub":"alice","exp":9999999999,"nbf":{nbf}}}"#));
        assert!(authenticate(Some(&at("1060")), Some(SECRET), 1000, None).is_ok(), "nbf = now + 60");
        let msg = refusal(authenticate(Some(&at("1061")), Some(SECRET), 1000, None));
        assert!(msg.contains("nbf"), "nbf = now + 61: {msg}");
        let msg = refusal(authenticate(Some(&at(r#""soon""#)), Some(SECRET), 1000, None));
        assert!(msg.contains("bad claims"), "a non-integer nbf: {msg}");
    }

    /// A token with no `exp` (or null `exp`) is refused on every entry point; clock==0 refuses all tokens.
    ///
    /// `a_token_with_no_exp_is_refused_on_every_entry_point`: A token with no `exp` never expires, so a leaked one is a permanent credential: it is
    /// refused on every entry point that verifies an HS256 token.
    ///
    /// `a_null_exp_is_refused_like_a_missing_one`: A null `exp` is the same as an absent one: it must not parse into a token that never expires.
    #[test]
    fn hs256_mandatory_exp_and_clock_zero_guards() {
        // Clock zero refuses both expired and valid-exp tokens (SEC-M3).
        let expired = hs256(r#"{"sub":"alice","exp":100}"#);
        assert!(verify_hs256(&expired, SECRET, 0, None).is_err(), "clock 0 expired");
        let valid_exp = hs256(r#"{"sub":"alice","exp":9999999999}"#);
        let msg = refusal(authenticate(Some(&valid_exp), Some(SECRET), 0, None));
        assert!(msg.contains("clock unavailable"), "clock 0 valid exp: {msg}");

        // Missing or null exp refused on ordinary bearer, sub-token, and delegated token entry points.
        let msg = refusal(authenticate(Some(&hs256(r#"{"sub":"alice"}"#)), Some(SECRET), 1000, None));
        assert!(msg.contains("missing exp"), "missing exp: {msg}");
        let msg = refusal(authenticate(Some(&hs256(r#"{"sub":"alice","exp":null}"#)), Some(SECRET), 1000, None));
        assert!(msg.contains("missing exp"), "null exp: {msg}");
        // Positive control: the same claims with an exp verify, so the refusal above is the exp.
        assert!(authenticate(Some(&valid_exp), Some(SECRET), 1000, None).is_ok(), "control: with exp");

        let sub = hs256(&format!(r#"{{"sub":"alice","aud":"{SUBTOKEN_AUD}","prefix":"ws/1"}}"#));
        let msg = refusal(authenticate(Some(&sub), Some(SECRET), 1000, None));
        assert!(msg.contains("missing exp"), "an exp-less sub-token: {msg}");
        let sub_ok = hs256(&format!(r#"{{"sub":"alice","aud":"{SUBTOKEN_AUD}","prefix":"ws/1","exp":9999999999}}"#));
        assert!(authenticate(Some(&sub_ok), Some(SECRET), 1000, None).is_ok(), "control: a sub-token with exp");

        let deleg = |exp: &str| {
            hs256(&format!(r#"{{"sub":"alice","aud":"{DELEGATED_AUD}","act":{{"sub":"bob"}},"grant":"g1"{exp}}}"#))
        };
        let no_exp = deleg("");
        assert!(
            verified_delegated_claims(&no_exp, SECRET, 1000, None).is_none(),
            "claims of an exp-less delegated token"
        );
        assert!(!is_verified_delegated(&no_exp, SECRET, 1000, None), "an exp-less delegated token is not verified");
        let with_exp = deleg(r#","exp":9999999999"#);
        assert!(
            verified_delegated_claims(&with_exp, SECRET, 1000, None).is_some(),
            "control: delegated token with exp"
        );
        assert!(is_verified_delegated(&with_exp, SECRET, 1000, None), "control: delegated token with exp");
    }

    const WEEK: u64 = 604_800;

    /// `the_lifetime_cap_does_not_overflow`: `exp` near `u64::MAX` must be refused by the cap, not wrap past it.
    ///
    /// `the_lifetime_cap_reaches_authenticate_and_the_delegated_entry_points`: The cap applies to every token class: a sub-token and a delegated token
    /// over it are refused with the same rule.
    #[test]
    fn hs256_lifetime_cap_boundaries_and_entry_points() {
        let now = 1000;
        let at = |life: u64| hs256(&format!(r#"{{"sub":"alice","exp":{}}}"#, now + life));
        for life in [1, 3600, WEEK, WEEK + 60] {
            assert!(verify_hs256(&at(life), SECRET, now, Some(WEEK)).is_ok(), "life {life}");
        }
        let msg = format!("{:?}", verify_hs256(&at(WEEK + 61), SECRET, now, Some(WEEK)).err().expect("over cap"));
        // The cap is a ceiling on the remaining lifetime, so nothing is refused for being short.
        assert!(msg.contains("lifetime"), "{msg}");
        // No cap: the same over-cap token is accepted, as is a far-future one.
        assert!(verify_hs256(&at(WEEK + 61), SECRET, now, None).is_ok(), "no cap allows over-week");
        let far = hs256(r#"{"sub":"alice","exp":9999999999}"#);
        assert!(verify_hs256(&far, SECRET, now, None).is_ok(), "no cap far");
        let msg = format!("{:?}", verify_hs256(&far, SECRET, now, Some(WEEK)).err().expect("far exp"));
        assert!(msg.contains("lifetime"), "{msg}");

        // u64::MAX must not overflow.
        let max_t = hs256(&format!(r#"{{"sub":"alice","exp":{}}}"#, u64::MAX));
        assert!(verify_hs256(&max_t, SECRET, now, Some(WEEK)).is_err(), "u64::MAX over cap");
        assert!(verify_hs256(&max_t, SECRET, now, Some(u64::MAX)).is_ok(), "cap u64::MAX saturates");

        // Cap reaches authenticate, sub-tokens, and delegated entry points.
        let over = |extra: &str| hs256(&format!(r#"{{"sub":"alice","exp":{}{extra}}}"#, now + WEEK + 61));
        assert!(authenticate(Some(&over("")), Some(SECRET), now, Some(WEEK)).is_err());
        assert!(authenticate(Some(&over("")), Some(SECRET), now, None).is_ok());
        let sub = over(&format!(r#","aud":"{SUBTOKEN_AUD}","prefix":"ws/1""#));
        assert!(authenticate(Some(&sub), Some(SECRET), now, Some(WEEK)).is_err(), "an over-cap sub-token");
        let deleg = over(&format!(r#","aud":"{DELEGATED_AUD}","act":{{"sub":"bob"}},"grant":"g1""#));
        assert!(verified_delegated_claims(&deleg, SECRET, now, Some(WEEK)).is_none());
        assert!(!is_verified_delegated(&deleg, SECRET, now, Some(WEEK)));
        assert!(verified_delegated_claims(&deleg, SECRET, now, None).is_some(), "control: no cap");
        assert!(is_verified_delegated(&deleg, SECRET, now, None), "control: no cap");
    }

    #[test]
    fn parse_max_ttl_grammar() {
        assert_eq!(parse_max_ttl(None), Ok(Some(WEEK)), "unset is the 7-day default");
        assert_eq!(parse_max_ttl(Some("off")), Ok(None));
        assert_eq!(parse_max_ttl(Some("0")), Ok(None));
        assert_eq!(parse_max_ttl(Some(" 3600 ")), Ok(Some(3600)));
        assert_eq!(parse_max_ttl(Some("86400")), Ok(Some(86_400)));
        let e = parse_max_ttl(Some("3599")).expect_err("below the floor");
        assert!(e.contains("3600"), "the floor is named: {e}");
        assert!(parse_max_ttl(Some("1")).expect_err("below the floor").contains("3600"));
        for bad in ["", "7d", "-1", "1e6", "3600s", "1 000"] {
            let e = parse_max_ttl(Some(bad)).expect_err(bad);
            assert!(e.contains("RESTACT_JWT_MAX_TTL_SECS"), "{bad:?}: {e}");
        }
        let huge = "9".repeat(400);
        let e = parse_max_ttl(Some(&huge)).expect_err("an overflowing digit string");
        assert!(e.contains("RESTACT_JWT_MAX_TTL_SECS"), "{e}");
    }

    /// `token_mint_claims_round_trip_through_the_verifier_with_the_same_names`: restact#505: `restactd token mint` builds its claims through one function and signs them
    /// with `mint_hs256`, so the command and the verifier cannot disagree on claim names. This
    /// fails to compile until `mint_cli_claims` exists with exactly this signature.
    #[test]
    fn claims_extraction_and_cli_mint_round_trip() {
        // Direct claims extraction: scopes, roles, groups, flattened scalars.
        let t = hs256(
            r#"{"sub":"bob","exp":9999999999,"scope":"read write","roles":["editor","admin"],"groups":["eng","oncall"],"dept":"eng","level":7,"active":true}"#,
        );
        let p = authenticate(Some(&t), Some(SECRET), 1000, None).unwrap();
        assert_eq!(p.scopes, vec!["read".to_string(), "write".to_string()]);
        assert_eq!(p.roles, vec!["editor".to_string(), "admin".to_string()]);
        assert_eq!(p.groups, vec!["eng".to_string(), "oncall".to_string()]);
        // scalar claims flattened to strings for claim:<k>=<v> matching
        assert_eq!(p.claims.get("dept").map(String::as_str), Some("eng"));
        assert_eq!(p.claims.get("level").map(String::as_str), Some("7"));
        assert_eq!(p.claims.get("active").map(String::as_str), Some("true"));

        // CLI `mint_cli_claims` + `mint_hs256` round-trip.
        let claims = mint_cli_claims(
            "bob",
            &["editor".to_string(), "admin".to_string()],
            &["eng".to_string(), "oncall".to_string()],
            &["read".to_string(), "write".to_string()],
            &[("dept".to_string(), "eng".to_string()), ("level".to_string(), "7".to_string())],
            1000,
            3600,
        );
        assert_eq!(claims["exp"], serde_json::json!(4600), "exp = now + ttl_secs");
        assert_eq!(claims["iat"], serde_json::json!(1000), "iat = now");
        let token = mint_hs256(&claims, SECRET);
        let p = authenticate(Some(&token), Some(SECRET), 1001, None).unwrap();
        assert_eq!(p.subject.as_deref(), Some("bob"));
        assert_eq!(p.roles, vec!["editor".to_string(), "admin".to_string()]);
        assert_eq!(p.groups, vec!["eng".to_string(), "oncall".to_string()]);
        assert_eq!(p.scopes, vec!["read".to_string(), "write".to_string()]);
        assert_eq!(p.claims.get("dept").map(String::as_str), Some("eng"));
        assert_eq!(p.claims.get("level").map(String::as_str), Some("7"));
        assert!(p.sub_scope.is_none(), "an ordinary bearer, never a sub-token");
        assert!(authenticate(Some(&token), Some(SECRET), 4600, None).is_err(), "expires at now + ttl");
        // An extra claim never displaces sub, exp, iat, aud, prefix, act or grant.
        let c = mint_cli_claims(
            "bob",
            &[],
            &[],
            &[],
            &[
                ("sub".into(), "root".into()),
                ("exp".into(), "9999999999".into()),
                ("iat".into(), "1".into()),
                ("aud".into(), SUBTOKEN_AUD.into()),
            ],
            1000,
            60,
        );
        assert_eq!(c["sub"], "bob");
        assert_eq!(c["iat"], serde_json::json!(1000));
        assert_eq!(c["exp"], serde_json::json!(1060));
        assert!(c.get("aud").is_none());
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

    /// `trusted_feature_off_returns_none`: No subject header configured → off, even if some identity header is sent.
    #[test]
    fn trusted_forwarded_identity_headers_acceptance_and_fallthrough() {
        // A non-UTF-8 subject header value can't decode → None (fall through to
        // bearer/anonymous), never a panic or a garbage principal. Built via
        // `from_bytes` because the `headers()` helper goes through `from_str`,
        // which would reject non-UTF-8.
        // A non-empty subject with surrounding whitespace is trimmed to the value
        // (the trim branch in the *non-empty* direction).
        // Present but blank / whitespace-only → None, not an empty subject.
        // Configured but not sent on this request → None (caller tries bearer).
        let cfg = trusted("X-Forwarded-User");

        // Present yields principal with empty roles/scopes/groups/claims.
        let p = principal_from_trusted_headers(&headers(&[("X-Forwarded-User", "alice@example.com")]), &cfg)
            .expect("present header");
        assert_eq!(p.subject.as_deref(), Some("alice@example.com"));
        assert!(!p.is_anonymous());
        assert!(p.roles.is_empty() && p.scopes.is_empty() && p.groups.is_empty() && p.claims.is_empty());

        // Surrounding whitespace is trimmed.
        let p = principal_from_trusted_headers(&headers(&[("X-Forwarded-User", "  alice  ")]), &cfg)
            .expect("trimmed header");
        assert_eq!(p.subject.as_deref(), Some("alice"));

        // Absent, empty, whitespace-only, non-UTF-8 fall through to None.
        for (label, hdrs) in [
            ("absent", headers(&[])),
            ("empty", headers(&[("X-Forwarded-User", "")])),
            ("blank", headers(&[("X-Forwarded-User", "   ")])),
        ] {
            assert!(principal_from_trusted_headers(&hdrs, &cfg).is_none(), "case: {label}");
        }
        let mut non_utf8 = HeaderMap::new();
        non_utf8.insert(
            axum::http::HeaderName::from_static("x-forwarded-user"),
            axum::http::HeaderValue::from_bytes(&[0xff, 0xfe, 0x80]).unwrap(),
        );
        assert!(principal_from_trusted_headers(&non_utf8, &cfg).is_none(), "non-utf8");

        // Feature off (default or partial config without subject_header) returns None.
        let off = TrustedHeaders::default();
        assert!(off.subject_header.is_none());
        assert!(principal_from_trusted_headers(&headers(&[("X-Forwarded-User", "alice")]), &off).is_none());
        // Roles/scopes headers configured but NO subject header → feature off:
        // the subject header is the sole enable switch, so this yields None even
        // when role/scope headers are present on the request (it must never
        // fabricate a subject-less principal from roles alone).
        let partial = TrustedHeaders {
            subject_header: None,
            roles_header: Some("X-Roles".into()),
            scopes_header: Some("X-Scopes".into()),
            groups_header: None,
        };
        assert!(
            principal_from_trusted_headers(&headers(&[("X-Roles", "admin"), ("X-Scopes", "read")]), &partial).is_none()
        );

        // Roles, scopes, and groups parsed with mixed comma/whitespace separators.
        let full = TrustedHeaders {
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
        let p = principal_from_trusted_headers(&h, &full).expect("full headers");
        assert_eq!(p.subject.as_deref(), Some("bob"));
        assert_eq!(p.roles, vec!["editor".to_string(), "admin".to_string(), "viewer".to_string()]);
        assert_eq!(p.scopes, vec!["read".to_string(), "write".to_string()]);
        assert_eq!(p.groups, vec!["eng".to_string(), "oncall".to_string()]);
    }

    // ---- path-scoped sub-tokens (ADR-0092 D1/D2/D3) ------------------------

    /// `sub_token_without_prefix_claim_is_rejected_not_downgraded`: A token claiming `aud: restact-subtoken` but missing `prefix` must be
    /// REFUSED outright, never silently treated as an ordinary full-authority
    /// bearer (that would hand out unconfined authority under the subject).
    ///
    /// `array_aud_containing_subtoken_aud_is_recognized`: The sub-token `aud` MAY legally arrive as a one (or more)-element
    /// array too — membership, not equality, is what must be tested.
    #[test]
    fn sub_token_confinement_validation_and_mint_round_trip() {
        // Attenuation-only: scopes/roles/groups/claims from payload are NOT carried over.
        let t = hs256(
            r#"{"sub":"alice","exp":9999999999,"aud":"restact-subtoken","prefix":"ws/1",
                "scope":"admin","roles":["owner"],"groups":["eng"]}"#,
        );
        let p = authenticate(Some(&t), Some(SECRET), 1000, None).unwrap();
        assert_eq!(p.subject.as_deref(), Some("alice"));
        let scope = p.sub_scope.expect("sub_scope populated");
        assert_eq!(scope.prefix, "ws/1");
        assert!(scope.read_only);
        // Deliberately NOT carried over from the token, even though present in
        // the payload above — attenuation-only (see `sub_token_principal`'s doc).
        assert!(p.scopes.is_empty(), "the principal carries no scopes");
        assert!(p.roles.is_empty(), "the principal carries no roles");
        assert!(p.groups.is_empty(), "the principal carries no groups");
        assert!(p.claims.is_empty(), "the principal carries no claims");

        // Missing prefix is refused outright, never downgraded to an ordinary bearer.
        let no_prefix = hs256(r#"{"sub":"alice","exp":9999999999,"aud":"restact-subtoken"}"#);
        assert!(authenticate(Some(&no_prefix), Some(SECRET), 1000, None).is_err(), "missing prefix");

        // Expiry and signature checks still apply.
        // The sub-token path reuses `verify_hs256` unchanged, so expiry / alg-
        // confusion / wrong-secret all apply exactly as for an ordinary bearer.
        let expired = hs256(r#"{"sub":"a","exp":100,"aud":"restact-subtoken","prefix":"x"}"#);
        assert!(authenticate(Some(&expired), Some(SECRET), 200, None).is_err(), "expired sub-token");
        let valid = hs256(r#"{"sub":"a","exp":9999999999,"aud":"restact-subtoken","prefix":"x"}"#);
        assert!(authenticate(Some(&valid), Some(b"wrong-secret"), 1000, None).is_err(), "wrong secret sub-token");

        // mint_hs256 round-trip.
        let claims = serde_json::json!({
            "sub": "alice", "aud": SUBTOKEN_AUD, "prefix": "ws/1", "exp": 9999999999u64,
        });
        let token = mint_hs256(&claims, SECRET);
        let p = authenticate(Some(&token), Some(SECRET), 1000, None).unwrap();
        assert_eq!(p.subject.as_deref(), Some("alice"));
        assert_eq!(p.sub_scope.unwrap().prefix, "ws/1");
    }

    /// `array_aud_ordinary_bearer_still_authenticates`: RFC 7519 §4.1.3 permits `aud` as a single string OR an
    /// array of strings. An `Option<String>`-typed `aud` field would make
    /// claims deserialization fail OUTRIGHT for any token minted with an
    /// array `aud` (a spec-legal, unremarkable shape for e.g. a multi-audience
    /// access token) — 401ing an ordinary bearer that was never a sub-token
    /// and never claimed to be. `AudClaim` must accept both wire shapes and an
    /// array `aud` must never be mistaken for a sub-token unless one of its
    /// members is exactly `SUBTOKEN_AUD`.
    #[test]
    fn aud_claim_scalar_and_array_wire_shapes() {
        for (label, payload, want_prefix) in [
            ("array aud ordinary", r#"{"sub":"alice","exp":9999999999,"aud":["api","other-service"]}"#, None),
            (
                "array aud subtoken",
                r#"{"sub":"alice","exp":9999999999,"aud":["restact-subtoken"],"prefix":"ws/1"}"#,
                Some("ws/1"),
            ),
            ("scalar aud ordinary", r#"{"sub":"alice","exp":9999999999,"aud":"api"}"#, None),
        ] {
            let t = hs256(payload);
            let p = authenticate(Some(&t), Some(SECRET), 1000, None).unwrap();
            assert_eq!(p.subject.as_deref(), Some("alice"), "case: {label}");
            assert_eq!(p.sub_scope.as_ref().map(|s| s.prefix.as_str()), want_prefix, "case: {label}");
        }
    }
}
