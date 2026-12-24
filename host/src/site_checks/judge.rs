//! What a check is shown of one frame's result and what its verdict becomes (ADR-0220 D4, D5, D7, D10).

use std::any::Any;
use std::borrow::Cow;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Instant;

use serde_json::Value;

use super::registry::Covering;
use super::{SiteKind, SiteResult, CHECK_FAILED_DETAIL, REFUSED_DETAIL, RESULT_REFUSED_CODE};
use crate::wasm_exec::InvokeError;
use crate::Principal;

const ERROR_MEDIA_TYPE: &str = "text/plain; charset=utf-8";
const MAX_JSON_DEPTH: usize = 64;

pub(crate) fn refused() -> InvokeError {
    InvokeError::Refused { code: RESULT_REFUSED_CODE.to_string(), detail: REFUSED_DETAIL.to_string() }
}

fn check_failed() -> InvokeError {
    InvokeError::Internal(CHECK_FAILED_DETAIL.to_string())
}

/// A verdict given after the deadline is dropped, whatever it says.
fn in_time(deadline: Instant) -> Result<(), InvokeError> {
    if Instant::now() < deadline {
        Ok(())
    } else {
        Err(InvokeError::Timeout)
    }
}

/// The code and detail a caller would get for `e`; `None` for an end of the host's own, which no check sees.
pub(crate) fn shown(e: &InvokeError) -> Option<(&str, Cow<'_, str>)> {
    use InvokeError as E;
    Some(match e {
        E::Guest { code, message } => (code, message.into()),
        E::ScriptLimit { limit, detail } => (limit.code(), detail.into()),
        E::VerbFailed(failure) => (failure.code(), failure.detail().into()),
        E::Refused { code, detail } => (code, detail.into()),
        E::Forbidden(m) => ("forbidden", m.into()),
        E::PropertyFinal(m) => ("property-final", m.into()),
        E::PreconditionFailed(m) => ("precondition-failed", m.into()),
        E::Quota(hit) => ("quota", hit.detail().into()),
        E::TooLarge(m) => ("object-too-large", m.into()),
        E::BadRequest(m) | E::BadParameter { detail: m, .. } => ("invalid-input", m.into()),
        E::NotFound => ("not-found", "not found".into()),
        E::VerbNotDeployed => ("verb-not-deployed", "no verb deployed".into()),
        E::Unauthorized => ("unauthorized", "authentication required".into()),
        E::FunctionSideEffect(m) => ("forbidden-side-effect", m.into()),
        E::BlockedByVerbs { detail, .. } => ("object-binding", detail.into()),
        E::Timeout
        | E::OutOfMemory
        | E::OutOfFuel
        | E::BudgetExhausted
        | E::Composition(_)
        | E::MethodMismatch(_)
        | E::Remote { .. }
        | E::Trap(_)
        | E::Unavailable(_)
        | E::Busy { .. }
        | E::Superseded(_)
        | E::Internal(_) => return None,
    })
}

/// The checks covering one call.
pub(crate) struct Judge<'a> {
    pub(crate) covering: Covering<'a>,
    /// Without a leading slash, never re-joined.
    pub(crate) route: &'a str,
    pub(crate) caller: &'a Principal,
}

impl Judge<'_> {
    /// What the frame answers for its error `e`: `e` itself unless a check sees it and does not accept it.
    pub(crate) fn raised(&self, e: InvokeError, deadline: Instant) -> InvokeError {
        let Some((code, message)) = shown(&e) else { return e };
        match (self.error(code, &message, deadline), e) {
            (Ok(()), e) => e,
            // A refused failure keeps its `restact_failure` for who may replace the code.
            (Err(InvokeError::Refused { .. }), InvokeError::VerbFailed(mut failure)) => {
                failure.answer_as(RESULT_REFUSED_CODE, REFUSED_DETAIL);
                InvokeError::VerbFailed(failure)
            }
            (Err(instead), _) => instead,
        }
    }

    /// `Err` is what the caller gets instead of a function's answer.
    pub(crate) fn function(
        &self,
        bytes: &[u8],
        media_type: Option<&str>,
        deadline: Instant,
    ) -> Result<(), InvokeError> {
        // Before anything is parsed: this bounds what one result costs the hooks.
        if bytes.len() > crate::MAX_REQUEST_BODY_BYTES {
            return Err(check_failed());
        }
        in_time(deadline)?;
        let media_type = crate::invoke::served_media_type(media_type);
        let (json, utf8) = classify(media_type);
        let value = if json { parse(bytes) } else { None };
        in_time(deadline)?;
        // A reader could parse what the strict parser does not, so it is refused unseen.
        if json && value.is_none() {
            return Err(refused());
        }
        let text = if utf8 { std::str::from_utf8(bytes).ok() } else { None };
        let strings = text.map(|text| {
            let Some(value) = &value else { return vec![text] };
            let mut found = Vec::new();
            decoded(value, &mut found);
            found
        });
        self.run(&SiteResult {
            kind: SiteKind::Function,
            bytes,
            media_type,
            value: value.as_ref(),
            strings: strings.as_deref(),
            code: None,
            message: None,
            route: self.route,
            caller: self.caller,
            deadline,
        })
    }

    /// `Err` is what the caller gets instead of the error.
    pub(crate) fn error(&self, code: &str, message: &str, deadline: Instant) -> Result<(), InvokeError> {
        if self.covering.checks(SiteKind::Error).next().is_none() {
            return Ok(());
        }
        if message.len() > crate::MAX_REQUEST_BODY_BYTES {
            return Err(check_failed());
        }
        in_time(deadline)?;
        self.run(&SiteResult {
            kind: SiteKind::Error,
            bytes: message.as_bytes(),
            media_type: ERROR_MEDIA_TYPE,
            value: None,
            strings: Some(&[code, message]),
            code: Some(code),
            message: Some(message),
            route: self.route,
            caller: self.caller,
            deadline,
        })
    }

    /// Every covering check in order, up to the first that does not accept. No lock is held here.
    fn run(&self, result: &SiteResult<'_>) -> Result<(), InvokeError> {
        for (index, rule, check) in self.covering.checks(result.kind) {
            in_time(result.deadline)?;
            let said = catch_unwind(AssertUnwindSafe(|| check(result)));
            // Logged before the clock is read, which would otherwise hide the failure.
            let failure = match &said {
                Ok(Ok(_)) => None,
                Ok(Err(text)) => Some(text.as_str()),
                Err(panic) => Some(panic_text(panic.as_ref())),
            };
            if let Some(text) = failure {
                let name = rule.name(index);
                let text = crate::failure::log_safe(text);
                tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, "{name} failed: {text}");
            }
            in_time(result.deadline)?;
            match said {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    let name = rule.name(index);
                    tracing::debug!(target: crate::telemetry::facade::TARGET_INVOKE, "{name} refused a result");
                    return Err(refused());
                }
                _ => return Err(check_failed()),
            }
        }
        Ok(())
    }
}

fn panic_text(panic: &(dyn Any + Send)) -> &str {
    let text = panic.downcast_ref::<&str>().copied();
    text.or_else(|| panic.downcast_ref::<String>().map(String::as_str)).unwrap_or("a panic with no message")
}

/// Whether the type is JSON, and whether its text may be read as UTF-8. Parameters are split on every `;`, which
/// can only find a charset too many, never miss one.
fn classify(media_type: &str) -> (bool, bool) {
    let mut parts = media_type.split(';');
    let essence = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let json = essence == "application/json" || essence == "text/json" || essence.ends_with("+json");
    let utf8 = parts.filter_map(|p| p.split_once('=')).all(|(name, value)| {
        !name.trim().eq_ignore_ascii_case("charset") || value.trim().trim_matches('"').eq_ignore_ascii_case("utf-8")
    });
    (json, utf8)
}

/// `None` for anything the strict parser refuses or nested past [`MAX_JSON_DEPTH`].
fn parse(bytes: &[u8]) -> Option<Value> {
    let value = crate::strict_json::from_slice_allow_nul(bytes).ok()?;
    within(&value, MAX_JSON_DEPTH).then_some(value)
}

fn within(value: &Value, levels: usize) -> bool {
    match value {
        Value::Array(items) => levels > 0 && items.iter().all(|v| within(v, levels - 1)),
        Value::Object(members) => levels > 0 && members.values().all(|v| within(v, levels - 1)),
        _ => true,
    }
}

/// Every string and member name, depth first, each name before its value. [`within`] has bounded the depth.
fn decoded<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
    match value {
        Value::String(s) => found.push(s),
        Value::Array(items) => items.iter().for_each(|v| decoded(v, found)),
        Value::Object(members) => {
            for (name, v) in members {
                found.push(name);
                decoded(v, found);
            }
        }
        _ => {}
    }
}
