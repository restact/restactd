//! The deploy-time checks of a verify secret reference, in the draft's order (ADR-0161 D22).

use crate::secrets::{SecretValue, SecretsBackend};
use crate::wasm_exec::ParamCause;

use super::webhook::schemes::{decode_key, Scheme};
use super::VerifyDecl;

/// A refused check: the rule's own code and the detail a deployer acts on.
pub(crate) struct Refusal {
    pub(crate) code: &'static str,
    pub(crate) detail: String,
    pub(crate) cause: ParamCause,
}

const TOO_SHORT: &str = "the secret is shorter than the 16 bytes webhook verification needs; generate a longer one at the sender (GitHub accepts any length; `openssl rand -hex 32` gives 64 characters) and write it to the reference again";

const NOT_BASE64: &str = "the secret is not valid base64; a standard-webhooks secret is the base64 key the sender shows, with or without its whsec_ prefix, and decodes to at least 16 bytes";

/// A reference as shown in a detail: escaped and clipped, since it is the deployer's own input.
fn shown(reference: &str) -> String {
    format!("\"{}\"", reference.chars().flat_map(char::escape_default).take(64).collect::<String>())
}

/// Resolve a reference into a `SecretValue`; `None` when the backend holds nothing or fails,
/// which a caller treats as "cannot check here". The deploy check and the delivery path share it.
pub(crate) fn resolve_secret(backend: &dyn SecretsBackend, reference: &str) -> Option<SecretValue> {
    backend.resolve(reference).ok().flatten().map(SecretValue::new)
}

fn refuse(code: &'static str, detail: String) -> Result<Vec<String>, Refusal> {
    // Only the reference's own path is named: the other rules depend on what the reference holds or who may read it.
    let cause =
        if code == crate::egress::SECRET_NOT_MOUNT { ParamCause::Sent(&["verify_secret"]) } else { ParamCause::NONE };
    Err(Refusal { code, detail, cause })
}

/// The entries a reference's `verifiers` member lists, parsed as `connectors` is: a string
/// holding a JSON array. `Err` says why the member is malformed, so a malformed member lists
/// nothing.
pub(crate) fn listed(record: &crate::store::Attrs) -> Result<Vec<(String, String)>, &'static str> {
    let raw = match record.get("verifiers") {
        None => return Ok(Vec::new()),
        Some(serde_json::Value::String(raw)) => raw,
        Some(_) => return Err("`verifiers` is not a string"),
    };
    let serde_json::Value::Array(items) =
        serde_json::from_str::<serde_json::Value>(raw).map_err(|_| "`verifiers` is not JSON")?
    else {
        return Err("`verifiers` is not a JSON array of {route, owner} objects");
    };
    let mut out = Vec::new();
    for item in &items {
        let entry = item
            .as_object()
            .and_then(|o| Some((o.get("route")?.as_str()?.to_string(), o.get("owner")?.as_str()?.to_string())));
        match entry {
            Some(e) => out.push(e),
            None => return Err("`verifiers` is not a JSON array of {route, owner} objects"),
        }
    }
    Ok(out)
}

/// Run the secret checks for the verify gate `v` of `route` owned by `owner`: not under the
/// mount, not readable by the deployer, not bound to this route and owner, then too short where
/// the key resolves. `read` is the deployer's own read of the reference, so a reference they
/// cannot read answers as an absent one and reveals nothing of its members. `Ok` carries the
/// warnings.
pub(crate) fn check_secret(
    mount: Option<&str>,
    v: &VerifyDecl,
    route: &str,
    owner: &str,
    read: impl FnOnce(&str) -> Option<crate::store::Attrs>,
    resolve: impl FnOnce(&str) -> Option<SecretValue>,
) -> Result<Vec<String>, Refusal> {
    let reference = v.secret.as_str();
    let canonical = reference.split('/').all(|seg| !seg.is_empty());
    if !canonical || !mount.is_some_and(|m| crate::secrets::mount_matches(m, reference)) {
        return refuse(
            crate::egress::SECRET_NOT_MOUNT,
            format!(
                "{} is not a canonical path under the configured secrets mount; rule secret-not-mount",
                shown(reference)
            ),
        );
    }
    let reference_shown = shown(reference);
    let Some(record) = read(reference) else {
        return refuse(
            crate::egress::SECRET_DENIED,
            format!("no secret reference readable at {reference_shown} for this principal; rule secret-denied"),
        );
    };
    let json = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let entry = format!(r#"{{"route":{},"owner":{}}}"#, json(route), json(owner));
    let routes = match listed(&record) {
        Ok(l) => l,
        Err(why) => {
            return refuse(
                crate::egress::SECRET_NOT_BOUND,
                format!("the secret reference {reference_shown}: {why}; set it to a JSON array holding {entry}; rule secret-not-bound"),
            )
        }
    };
    if !routes.iter().any(|(r, o)| crate::registry::canonical_route(r) == route && o == owner) {
        return refuse(
            crate::egress::SECRET_NOT_BOUND,
            format!("the secret reference {reference_shown} does not list this route and owner in its `verifiers` member; add {entry}; rule secret-not-bound"),
        );
    }
    if let (Some(scheme), Some(stored)) = (Scheme::from_name(&v.scheme), resolve(reference)) {
        if decode_key(scheme, stored.expose_bytes()).is_err() {
            let base64_fault = scheme == Scheme::StandardWebhooks && {
                use base64::Engine as _;
                let raw = stored.expose_bytes();
                base64::engine::general_purpose::STANDARD.decode(raw.strip_prefix(b"whsec_").unwrap_or(raw)).is_err()
            };
            let why = if base64_fault { NOT_BASE64 } else { TOO_SHORT };
            return refuse(crate::egress::SECRET_TOO_SHORT, format!("{why}; rule secret-too-short"));
        }
    }
    let distinct: std::collections::BTreeSet<&str> = routes.iter().map(|(r, _)| r.as_str()).collect();
    let mut warnings = Vec::new();
    if distinct.len() > 1 {
        warnings.push("the secret reference lists more than one route in its `verifiers` member; a delivery signed with this secret is accepted once at each listed route".to_string());
    }
    Ok(warnings)
}
