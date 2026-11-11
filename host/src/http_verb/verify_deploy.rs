//! The deploy-time checks of a verify secret reference, in the draft's order (ADR-0161 D22).

use zeroize::Zeroizing;

use super::webhook::schemes::{decode_key, Scheme};
use super::VerifyDecl;

/// A refused check: the rule's own code and the detail a deployer acts on.
pub(crate) struct Refusal {
    pub(crate) code: &'static str,
    pub(crate) detail: String,
}

const TOO_SHORT: &str = "the secret is shorter than the 16 bytes webhook verification needs; generate a longer one at the sender (GitHub accepts any length; `openssl rand -hex 32` gives 64 characters) and write it to the reference again";

fn refuse(code: &'static str, detail: String) -> Result<Vec<String>, Refusal> {
    Err(Refusal { code, detail })
}

/// The entries a reference's `verifiers` member lists, parsed as `connectors` is: a string
/// holding a JSON array. `Err` says why the member is malformed, so a malformed member lists
/// nothing.
fn listed(record: &crate::store::Attrs) -> Result<Vec<(String, String)>, &'static str> {
    let raw = match record.get("verifiers") {
        None => return Ok(Vec::new()),
        Some(serde_json::Value::String(raw)) => raw,
        Some(_) => return Err("`verifiers` is not a string"),
    };
    let serde_json::Value::Array(items) = serde_json::from_str::<serde_json::Value>(raw).map_err(|_| "`verifiers` is not JSON")? else {
        return Err("`verifiers` is not a JSON array of {route, owner} objects");
    };
    let mut out = Vec::new();
    for item in &items {
        let entry = item.as_object().and_then(|o| Some((o.get("route")?.as_str()?.to_string(), o.get("owner")?.as_str()?.to_string())));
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
    resolve: impl FnOnce(&str) -> Option<Zeroizing<Vec<u8>>>,
) -> Result<Vec<String>, Refusal> {
    let reference = v.secret.as_str();
    if !mount.is_some_and(|m| crate::secrets::mount_matches(m, reference)) {
        return refuse(crate::egress::SECRET_NOT_MOUNT, format!("{reference:?} is not under the configured secrets mount; rule secret-not-mount"));
    }
    let Some(record) = read(reference) else {
        return refuse(crate::egress::SECRET_DENIED, format!("no secret reference readable at {reference:?} for this principal; rule secret-denied"));
    };
    let json = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let entry = format!(r#"{{"route":{},"owner":{}}}"#, json(route), json(owner));
    let routes = match listed(&record) {
        Ok(l) => l,
        Err(why) => {
            return refuse(
                crate::egress::SECRET_NOT_BOUND,
                format!("the secret reference {reference:?}: {why}; set it to a JSON array holding {entry}; rule secret-not-bound"),
            )
        }
    };
    if !routes.iter().any(|(r, o)| r == route && o == owner) {
        return refuse(
            crate::egress::SECRET_NOT_BOUND,
            format!("the secret reference {reference:?} does not list this route and owner in its `verifiers` member; add {entry}; rule secret-not-bound"),
        );
    }
    if let (Some(scheme), Some(stored)) = (Scheme::from_name(&v.scheme), resolve(reference)) {
        if decode_key(scheme, &stored).is_err() {
            return refuse(crate::egress::SECRET_TOO_SHORT, format!("{TOO_SHORT}; rule secret-too-short"));
        }
    }
    let distinct: std::collections::BTreeSet<&str> = routes.iter().map(|(r, _)| r.as_str()).collect();
    let mut warnings = Vec::new();
    if distinct.len() > 1 {
        warnings.push("the secret reference lists more than one route in its `verifiers` member; a delivery signed with this secret is accepted once at each listed route".to_string());
    }
    Ok(warnings)
}
