//! `identity-probe` — a test/diagnostic verb exercising the ambient
//! caller-identity capability (ADR-0027). A small command language over the
//! input payload, echoing the runs-as-caller principal back to the caller:
//!
//!   whoami        -> identity::subject()       -> subject | "anonymous"
//!   anon          -> identity::is-anonymous()  -> "true" | "false"
//!   roles         -> identity::roles()         -> comma-joined | ""
//!   scopes        -> identity::scopes()        -> comma-joined | ""
//!   groups        -> identity::groups()        -> comma-joined | ""
//!   claim <name>  -> identity::claim(name)     -> value | "<none>"
//!   kind          -> identity::subject-kind()  -> "real" | "pairwise"  (ADR-0173)
//!
//! Targets the `plugin-identity` world: identity is the ONLY host capability it
//! imports (no object data, no composition), proving a verb can read its caller
//! without any grant — the capability is ambient, like `host.log`.
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::rest_act::plugin::identity;
use bindings::{Guest, InvocationError, Payload};

struct Component;

fn err(code: &str, msg: &str) -> InvocationError {
    InvocationError { code: code.to_string(), message: msg.to_string() }
}

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let s = String::from_utf8(input).map_err(|_| err("invalid-input", "not UTF-8"))?;
        let mut it = s.splitn(2, ' ');
        let cmd = it.next().unwrap_or("");
        let rest = it.next().unwrap_or("").trim();
        let out = match cmd {
            "whoami" => identity::subject().unwrap_or_else(|| "anonymous".into()),
            "anon" => identity::is_anonymous().to_string(),
            "roles" => identity::roles().join(","),
            "scopes" => identity::scopes().join(","),
            "groups" => identity::groups().join(","),
            "kind" => match identity::subject_kind() {
                identity::SubjectForm::Real => "real".to_string(),
                identity::SubjectForm::Pairwise => "pairwise".to_string(),
            },
            "claim" => identity::claim(rest).unwrap_or_else(|| "<none>".into()),
            _ => {
                return Err(err(
                    "invalid-input",
                    "commands: whoami|anon|roles|scopes|groups|claim <name>|kind",
                ))
            }
        };
        Ok(out.into_bytes())
    }
}

bindings::export!(Component with_types_in bindings);
