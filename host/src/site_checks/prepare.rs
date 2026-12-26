//! Preparations (ADR-0221 D6, D7): which definitions take one, running those that cover a call, and what they leave
//! for the frame. No host lock is held while a hook runs.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Instant;

use super::judge::{self, Judge};
use super::{AcceptFn, PrepareCall, Reading, INPUT_TOO_LARGE_DETAIL};
use crate::registry::DeployedVerb;
use crate::wasm_exec::{ExecCtx, InvokeError, VerbKind};

/// The replacement input is larger than a request may be.
pub(super) fn input_too_large() -> InvokeError {
    InvokeError::Refused { code: "payload-too-large".to_string(), detail: INPUT_TOO_LARGE_DETAIL.to_string() }
}

/// Whether a preparation may cover a call of this definition: an uploaded function that runs as its caller and
/// answers JSON.
pub(crate) fn eligible(dv: &DeployedVerb) -> bool {
    dv.native.is_none()
        && dv.kind == VerbKind::Function
        && dv.http.is_none()
        && !dv.runs_as_owner
        && dv.effective_produces().is_some_and(|p| judge::preparable(crate::invoke::served_media_type(Some(&p))))
}

/// What the preparations of one call keep for judging its answer. The guest is handed none of it.
#[derive(Default)]
pub(crate) struct Prepared {
    /// The smallest any of them set.
    pub(super) max_bytes: Option<usize>,
    /// Each predicate with its registration's place in the list.
    pub(super) accept: Vec<(usize, AcceptFn)>,
    /// In a worker, what names the predicates the parent holds for this call.
    pub(super) ticket: Option<u64>,
}

impl Judge<'_> {
    /// Run the covering preparations in order, up to the first that does not give one. The bytes returned replace the
    /// caller's input: those of the closest preparation that gave one.
    pub(crate) fn prepare(
        &self,
        exec: &ExecCtx,
        deadline: Instant,
    ) -> Result<(Option<Vec<u8>>, Prepared), InvokeError> {
        if let Some(asking) = &self.asking {
            return asking.prepare(self.route, deadline);
        }
        let mut input = None;
        let mut prepared = Prepared::default();
        for (index, rule, prepare) in self.covering.preparations() {
            judge::in_time(deadline)?;
            let mut call =
                PrepareCall { route: self.route, caller: self.caller, deadline, exec, reading: Reading::Unused };
            let said = catch_unwind(AssertUnwindSafe(|| prepare(&mut call)));
            let reading = call.reading;
            let failure = match &said {
                Err(panic) => Some(judge::panic_text(panic.as_ref())),
                Ok(Err(text)) => Some(text.as_str()),
                _ if matches!(reading, Reading::Twice) => Some("read may be called once"),
                Ok(Ok(Some(made))) if made.max_bytes == Some(0) => Some("max_bytes(0) accepts no answer"),
                Ok(Ok(_)) => None,
            };
            let broke = failure.is_some();
            // A failed read is the call's answer, so what the hook then says is not reported. Logged before the clock
            // is read, which would otherwise hide the failure.
            if let (Some(text), false) = (failure, matches!(reading, Reading::Failed(_))) {
                judge::log_failure(rule, index, text);
            }
            judge::in_time(deadline)?;
            if let Reading::Failed(e) = reading {
                judge::log_refusal(rule, index, "call");
                return Err(e);
            }
            if broke {
                return Err(judge::check_failed());
            }
            let Ok(Ok(Some(made))) = said else {
                judge::log_refusal(rule, index, "call");
                return Err(judge::refused());
            };
            prepared.max_bytes = [prepared.max_bytes, made.max_bytes].into_iter().flatten().min();
            if let (None, Some(value)) = (&input, &made.input) {
                let bytes = serde_json::to_vec(value).map_err(|_| judge::check_failed())?;
                if bytes.len() > crate::MAX_REQUEST_BODY_BYTES {
                    return Err(input_too_large());
                }
                input = Some(bytes);
            }
            prepared.accept.push((index, made.accept));
            judge::in_time(deadline)?;
        }
        Ok((input, prepared))
    }
}
