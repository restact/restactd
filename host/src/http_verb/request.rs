//! Request header extraction (ADR-0161 D12, D13): which header fields an HTTP verb is handed, read
//! from the raw map after the record resolves and before the verb runs. Pure: no I/O.

use std::collections::BTreeSet;

use axum::http::HeaderMap;

use super::{HttpDecl, ENV_REQUEST_HEADERS};

/// A refusal before the verb runs: `400` for a malformed request, `501` for a declared name the
/// server no longer offers.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub status: u16,
    pub detail: String,
}

impl From<Refusal> for crate::wasm_exec::InvokeError {
    fn from(r: Refusal) -> Self {
        match r.status {
            400 => Self::BadRequest(r.detail),
            _ => Self::Refused { code: "unsupported-feature".to_string(), detail: r.detail },
        }
    }
}

/// The fields whose definition admits a comma-separated list (RFC 9110, 5.3); any other field on more
/// than one line is refused, since joining it could change its meaning.
const LIST_FIELDS: [&str; 2] = ["accept", "accept-language"];

/// The pairs the declared names select from `raw`, in declaration order, each value trimmed. A name the
/// request lacks is absent. `ceiling` and `deny` are the server's effective values (D12).
///
/// The names come from the stored record, so every detail may name one, except a name on the deny: a
/// caller must not learn which fields the server reads identity from. No detail holds a request value.
pub(crate) fn extract(
    decl: &HttpDecl,
    ceiling: &[String],
    deny: &BTreeSet<String>,
    raw: &HeaderMap,
) -> Result<Vec<(String, String)>, Refusal> {
    // The record decides these, so they come before anything the request carries.
    for name in &decl.request_headers {
        let n = name.to_ascii_lowercase();
        if deny.contains(&n) {
            return Err(Refusal {
                status: 501,
                detail: "the verb declares a request header field that this server does not offer".to_string(),
            });
        }
        if !ceiling.contains(&n) {
            return Err(Refusal {
                status: 501,
                detail: format!("the verb declares the request header field '{n}', which this server does not offer; the operator adds it with {ENV_REQUEST_HEADERS}"),
            });
        }
    }
    let mut out: Vec<(String, String)> = Vec::new();
    for name in &decl.request_headers {
        let n = name.to_ascii_lowercase();
        if out.iter().any(|(k, _)| *k == n) {
            continue;
        }
        let mut values: Vec<&str> = Vec::new();
        for line in raw.get_all(n.as_str()) {
            let bytes = line.as_bytes();
            if !bytes.iter().all(|b| matches!(b, b'\t' | b' '..=b'~')) {
                return Err(Refusal {
                    status: 400,
                    detail: format!(
                        "the request header field '{n}' holds a byte other than visible ASCII, space and tab"
                    ),
                });
            }
            // Visible ASCII, space and tab are all valid UTF-8.
            let s = std::str::from_utf8(bytes).unwrap_or_default();
            values.push(s.trim_matches([' ', '\t']));
        }
        match values.as_slice() {
            [] => {}
            [one] => out.push((n, (*one).to_string())),
            many if LIST_FIELDS.contains(&n.as_str()) => out.push((n, many.join(", "))),
            _ => {
                return Err(Refusal {
                    status: 400,
                    detail: format!("the request header field '{n}' occurs on more than one field line"),
                });
            }
        }
    }
    Ok(out)
}

/// One `warning:` line per stored verb with declared names the effective ceiling or deny no longer
/// holds, listing every missing name, so the operator learns which routes answer `501` (ADR-0161 D12).
/// A denied name is not named, as in the refusal itself.
pub(crate) fn warn_lowered_ceiling(verbs: &[crate::registry::VerbInfo], ceiling: &[String], deny: &BTreeSet<String>) {
    for v in verbs {
        let Some(h) = &v.http else { continue };
        let mut missing: Vec<String> = Vec::new();
        let mut denied = false;
        for name in &h.request_headers {
            let n = name.to_ascii_lowercase();
            if deny.contains(&n) {
                denied = true;
            } else if !ceiling.contains(&n) && !missing.contains(&n) {
                missing.push(n);
            }
        }
        let mut why: Vec<String> = Vec::new();
        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(|n| format!("'{n}'")).collect();
            why.push(format!(
                "the request-header ceiling does not hold {} (add with {ENV_REQUEST_HEADERS})",
                names.join(", ")
            ));
        }
        if denied {
            why.push("it declares a request header field this server never hands a verb".to_string());
        }
        if !why.is_empty() {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "warning: the stored verb '{}' answers 501: {}",
                crate::egress::escape_field(&v.route),
                why.join("; ")
            );
        }
    }
}
