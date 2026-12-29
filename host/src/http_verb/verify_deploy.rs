//! The deploy-time checks of a verify secret reference, in the draft's order (ADR-0161 D22).

use axum::http::StatusCode;

use crate::auth::Principal;
use crate::secret_lookup::{NotBound, Refused, SecretRequest, SecretSource, SecretUse};
use crate::wasm_exec::{InvokeError, ParamCause};

use super::webhook::schemes::{decode_key, Scheme};
use super::VerifyDecl;

/// A refused check: the rule's own code and the detail a deployer acts on.
pub(crate) struct Refusal {
    pub(crate) status: StatusCode,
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

fn forbidden(code: &'static str, detail: String) -> Refusal {
    // Only the reference's own path is named: the other rules depend on what the reference holds or who may read it.
    let cause =
        if code == crate::egress::SECRET_NOT_MOUNT { ParamCause::Sent(&["verify_secret"]) } else { ParamCause::NONE };
    Refusal { status: StatusCode::FORBIDDEN, code, detail, cause }
}

/// Run the secret checks for the verify gate `v` of `route` owned by `owner`, as the deployer: may they use the
/// secret, is it bound to this route and owner, and is it long enough where there is a value. A secret that has none is
/// accepted, since the key can be set after the deployment. `Ok` carries the warnings.
pub(crate) fn check_secret(
    source: &SecretSource<'_>,
    v: &VerifyDecl,
    route: &str,
    owner: &str,
    deployer: &Principal,
) -> Result<Vec<String>, Refusal> {
    let reference = v.secret.as_str();
    let named = reference.strip_prefix('/').unwrap_or(reference);
    if matches!(source, SecretSource::Embedder(_)) && !crate::egress::valid_object_path(named) {
        return Err(Refusal {
            status: StatusCode::BAD_REQUEST,
            code: "invalid-input",
            detail: format!("verify_secret: {} is not the path of a secret", shown(reference)),
            cause: ParamCause::Sent(&["verify_secret"]),
        });
    }
    let request = SecretRequest { name: reference, principal: deployer, usage: SecretUse::Webhook { route, owner } };
    let granted = source.check(&request).map_err(|r| refused(reference, route, owner, r))?;
    let stored = match source.value(&request, &granted) {
        Ok(value) => Some(value),
        Err(Refused::NoValue) => None,
        Err(r) => return Err(refused(reference, route, owner, r)),
    };
    if let (Some(scheme), Some(stored)) = (Scheme::from_name(&v.scheme), stored) {
        if decode_key(scheme, stored.expose_bytes()).is_err() {
            let base64_fault = scheme == Scheme::StandardWebhooks && {
                use base64::Engine as _;
                let raw = stored.expose_bytes();
                base64::engine::general_purpose::STANDARD.decode(raw.strip_prefix(b"whsec_").unwrap_or(raw)).is_err()
            };
            let why = if base64_fault { NOT_BASE64 } else { TOO_SHORT };
            return Err(forbidden(crate::egress::SECRET_TOO_SHORT, format!("{why}; rule secret-too-short")));
        }
    }
    let mut warnings = Vec::new();
    if granted.several_routes {
        warnings.push("the secret reference lists more than one route in its `verifiers` member; a delivery signed with this secret is accepted once at each listed route".to_string());
    }
    Ok(warnings)
}

/// An embedder's answer for a deployment, with the question it was asked. The lookup can take as long as the service it
/// asks, so it is asked before the deployment takes a lock (ADR-0087).
pub(crate) struct Asked {
    verify: VerifyDecl,
    route: String,
    owner: String,
    answer: Result<Vec<String>, Refusal>,
}

impl Asked {
    pub(crate) fn ask(
        source: &SecretSource<'_>,
        verify: VerifyDecl,
        route: String,
        owner: String,
        deployer: &Principal,
    ) -> Self {
        let answer = check_secret(source, &verify, &route, &owner, deployer);
        Asked { verify, route, owner, answer }
    }

    /// The answer, if the deployment still asks the same question now that it holds its locks.
    pub(crate) fn answer(
        asked: Option<Self>,
        v: &VerifyDecl,
        route: &str,
        owner: &str,
    ) -> Result<Vec<String>, Refusal> {
        match asked {
            Some(a)
                if (&a.verify.secret, &a.verify.scheme) == (&v.secret, &v.scheme)
                    && (a.route.as_str(), a.owner.as_str()) == (route, owner) =>
            {
                a.answer
            }
            _ => Err(Refusal {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "unavailable",
                detail: "the verb changed while its secret was being checked, so nothing was deployed; try again"
                    .into(),
                cause: ParamCause::NONE,
            }),
        }
    }
}

/// A refused lookup in a deployer's words.
fn refused(reference: &str, route: &str, owner: &str, refused: Refused) -> Refusal {
    let shown = shown(reference);
    let json = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let entry = || format!(r#"{{"route":{},"owner":{}}}"#, json(route), json(owner));
    let unavailable = |detail: String| Refusal {
        status: StatusCode::SERVICE_UNAVAILABLE,
        code: "unavailable",
        detail,
        cause: ParamCause::NONE,
    };
    match refused {
        Refused::NotMount => forbidden(
            crate::egress::SECRET_NOT_MOUNT,
            format!("{shown} is not a canonical path under the configured secrets mount; rule secret-not-mount"),
        ),
        // A store fault is `unavailable`, not the refusal the check gives a record it could not see.
        Refused::Fault(InvokeError::Unavailable(detail)) => unavailable(detail),
        Refused::Fault(_) | Refused::NoValue | Refused::Failed => {
            unavailable(format!("the secret {shown} could not be checked, so nothing was deployed; try again"))
        }
        Refused::Denied => forbidden(
            crate::egress::SECRET_DENIED,
            format!("no secret reference readable at {shown} for this principal; rule secret-denied"),
        ),
        Refused::NotBound(NotBound::Malformed(why)) => forbidden(
            crate::egress::SECRET_NOT_BOUND,
            format!("the secret reference {shown}: {why}; set it to a JSON array holding {}; rule secret-not-bound", entry()),
        ),
        Refused::NotBound(NotBound::Unlisted) => forbidden(
            crate::egress::SECRET_NOT_BOUND,
            format!("the secret reference {shown} does not list this route and owner in its `verifiers` member; add {}; rule secret-not-bound", entry()),
        ),
        Refused::NotBound(NotBound::ByLookup) => forbidden(
            crate::egress::SECRET_NOT_BOUND,
            format!("the secret reference {shown} may not verify deliveries for this route and owner; rule secret-not-bound"),
        ),
    }
}
