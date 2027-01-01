//! The claims an operator names for a caller's roles and groups (ADR-0026).

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::server::listen::RefusalLog;
use crate::telemetry::facade::TARGET_AUTH;

/// Claims with a meaning of their own; the configured subject claim joins them.
const RESERVED: [&str; 9] = ["iss", "sub", "aud", "exp", "nbf", "iat", "jti", "scope", "act"];

/// The least time between two lines of one kind about one claim.
const CLAIM_LOG_SECS: u64 = 600;

/// A claim the operator names: a top-level claim name, or a JSON Pointer (RFC 6901) when it starts with `/`.
#[derive(Clone, Debug)]
pub(crate) struct ClaimName(String);

impl ClaimName {
    /// A refusal names `variable` and never quotes the value.
    pub(crate) fn parse(variable: &str, value: &str, subject_claim: &str) -> Result<Self, String> {
        let refuse = |why: &str| Err(format!("{variable} {why}"));
        if value.trim().is_empty() {
            return refuse("is blank");
        }
        if value.trim() != value {
            return refuse("has white space at an end");
        }
        if value.chars().any(char::is_control) {
            return refuse("holds a control character");
        }
        let first = match value.strip_prefix('/') {
            None => value.to_string(),
            Some(pointer) => {
                for part in pointer.split('/') {
                    if part.is_empty() {
                        return refuse("is a JSON Pointer with an empty part");
                    }
                    if part.split('~').skip(1).any(|rest| !rest.starts_with(['0', '1'])) {
                        return refuse("is a JSON Pointer with a `~` that is not `~0` or `~1`");
                    }
                }
                pointer.split('/').next().unwrap_or_default().replace("~1", "/").replace("~0", "~")
            }
        };
        if first == subject_claim || RESERVED.contains(&first.as_str()) {
            return refuse("names a claim that has a meaning of its own");
        }
        Ok(Self(value.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    fn find<'a>(&self, claims: &'a Value) -> Option<&'a Value> {
        if self.0.starts_with('/') {
            claims.pointer(&self.0)
        } else {
            claims.get(&self.0)
        }
    }
}

/// One claim mapped to a list of the principal, with what its log lines need.
pub(crate) struct MappedClaim {
    variable: &'static str,
    what: &'static str,
    name: ClaimName,
    /// The operator set the variable; a default that no token carries is no mistake.
    named: bool,
    carried: AtomicBool,
    wrong: RefusalLog,
    missing: RefusalLog,
}

impl MappedClaim {
    pub(crate) fn roles(name: Option<&ClaimName>) -> Self {
        Self::new("RESTACT_OIDC_ROLES_CLAIM", "roles", name)
    }

    pub(crate) fn groups(name: Option<&ClaimName>) -> Self {
        Self::new("RESTACT_OIDC_GROUPS_CLAIM", "groups", name)
    }

    fn new(variable: &'static str, what: &'static str, name: Option<&ClaimName>) -> Self {
        Self {
            variable,
            what,
            name: name.cloned().unwrap_or_else(|| ClaimName(what.to_string())),
            named: name.is_some(),
            carried: AtomicBool::new(false),
            wrong: RefusalLog::default(),
            missing: RefusalLog::default(),
        }
    }

    /// The claim's entries, or none unless every one is a string: part of a list would hide the mistake.
    pub(crate) fn values(&self, claims: &Value) -> Vec<String> {
        let Some(Value::Array(list)) = self.name.find(claims) else { return Vec::new() };
        list.iter().map(|v| v.as_str().map(String::from)).collect::<Option<_>>().unwrap_or_default()
    }

    /// Tells the operator about a claim of another form, or one that no token has carried. Lines hold the
    /// variable, a JSON type and a count, never a value.
    pub(crate) fn report(&self, claims: &Value, now: u64) {
        let Some(found) = self.name.find(claims) else {
            if self.named && !self.carried.load(Ordering::Relaxed) {
                if let Some(n) = self.missing.note_within(now, CLAIM_LOG_SECS) {
                    let line =
                        format!("{}: no token has carried this claim yet ({} without it)", self.variable, tokens(n));
                    tracing::info!(target: TARGET_AUTH, "{line}");
                }
            }
            return;
        };
        self.carried.store(true, Ordering::Relaxed);
        let form = match found {
            Value::Array(list) => match list.iter().find(|v| !v.is_string()) {
                None => return,
                Some(other) => format!("a list that holds {}", json_type(other)),
            },
            other => json_type(other).to_string(),
        };
        if let Some(n) = self.wrong.note_within(now, CLAIM_LOG_SECS) {
            let (variable, what) = (self.variable, self.what);
            let line = format!(
                "{variable}: the claim is {form}, not a list of strings; the caller has no {what} ({})",
                tokens(n)
            );
            tracing::warn!(target: TARGET_AUTH, "{line}");
        }
    }
}

fn tokens(n: u64) -> String {
    format!("{n} {}", if n == 1 { "token" } else { "tokens" })
}

fn json_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}
