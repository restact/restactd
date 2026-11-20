//! `restactd token mint` (restact#505): sign an HS256 bearer token with the server's own secret
//! check, claim names and signer.

use std::time::Duration;

/// Longest token life this command signs, further limited by the server's
/// `RESTACT_JWT_MAX_TTL_SECS` cap. An HS256 token cannot be revoked short of rotating the secret,
/// so the cap bounds how long a leaked one stays good.
const MAX_TTL: Duration = Duration::from_secs(30 * 86_400);

/// What `token mint` was asked for, as typed on the command line.
pub(super) struct MintArgs {
    pub(super) sub: Option<String>,
    pub(super) roles: Vec<String>,
    pub(super) groups: Vec<String>,
    pub(super) scopes: Vec<String>,
    pub(super) claims: Vec<String>,
    pub(super) ttl: Option<String>,
}

/// A signed token and its expiry (Unix seconds, equal to the token's `exp`).
pub(super) struct Minted {
    pub(super) token: String,
    pub(super) expires_at: u64,
}

fn check_subject(sub: &str) -> Result<(), String> {
    if sub.trim() != sub || sub.is_empty() {
        return Err("--sub must not be blank or start or end with whitespace".into());
    }
    // The host's own rule for a bearer credential, with the `client:` reservation on (a host
    // with delegation live refuses it): `anonymous`, `client:` and control characters.
    let rules = crate::auth::SubjectRules::default();
    if rules.classify(sub, "hs256", true).is_some() {
        return Err(format!("--sub {sub:?} is reserved: the host refuses a credential naming it"));
    }
    if sub.chars().any(crate::auth::is_format_char) {
        return Err("--sub must not contain control or format characters".into());
    }
    Ok(())
}

fn parse_claim(raw: &str) -> Result<(String, String), String> {
    let (k, v) = raw
        .split_once('=')
        .ok_or_else(|| format!("--claim {raw:?} must be K=V"))?;
    if k.is_empty() {
        return Err(format!("--claim {raw:?} has an empty name"));
    }
    if crate::auth::MINT_RESERVED_CLAIMS.contains(&k) {
        return Err(format!("--claim {k} is a claim the token sets itself and cannot be overridden"));
    }
    Ok((k.to_string(), v.to_string()))
}

pub(super) fn mint(args: MintArgs) -> Result<Minted, String> {
    let sub = args.sub.ok_or_else(|| "--sub is required".to_string())?;
    check_subject(&sub)?;
    // The server's own parse, so a malformed value refuses here as it does at boot, and a token
    // this command signs is never one the server's lifetime cap would refuse.
    let cap = crate::check_jwt_max_ttl_env()?.map(Duration::from_secs);
    let ttl = match &args.ttl {
        Some(raw) => super::duration::parse("--ttl", raw)?,
        None => Duration::from_secs(3600),
    };
    match cap {
        Some(cap) if cap < MAX_TTL => {
            if ttl > cap {
                return Err(format!(
                    "--ttl must not exceed {}s, the lifetime cap {} sets; raise it on the server and here, or use a shorter --ttl",
                    cap.as_secs(),
                    crate::auth::MAX_TTL_VAR
                ));
            }
        }
        _ if ttl > MAX_TTL => return Err("--ttl must not exceed 30d".into()),
        _ => {}
    }
    let claims = args
        .claims
        .iter()
        .map(|c| parse_claim(c))
        .collect::<Result<Vec<_>, _>>()?;
    // The same check the server runs at boot, so a blank, short or non-Unicode secret refuses the
    // same way, and a token minted here verifies on a server with this environment.
    let secret = crate::check_auth_env()?
        .ok_or_else(|| "RESTACT_JWT_SECRET is not set; the token is signed with it".to_string())?;
    let now = crate::store::now_unix();
    let payload = crate::auth::mint_cli_claims(&sub, &args.roles, &args.groups, &args.scopes, &claims, now, ttl.as_secs());
    let expires_at = now.saturating_add(ttl.as_secs());
    Ok(Minted { token: crate::auth::mint_hs256(&payload, &secret), expires_at })
}
