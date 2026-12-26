//! The worker's end of the site checks under process isolation: a `judge` or `prepare` frame for each verdict, which
//! only the parent's hooks give (ADR-0221). Anything short of a verdict fails the call.

use std::time::Instant;

use super::judge::{check_failed, in_time, refused};
use super::prepare::{input_too_large, Prepared};
use super::SiteKind;
use crate::frames::site::{
    encode_judge, encode_prepare, read_judge_answer, read_prepare_answer, HookCaller, JudgeHead, PrepareHead,
    PrepareVerdict, Verdict,
};
use crate::frames::{FrameError, FrameType};
use crate::http_verb::frame::HttpAnswer;
use crate::wasm_exec::InvokeError;

/// What the parent is told of a frame, besides its route.
pub(crate) struct Asking {
    /// The request's own root frame.
    pub(crate) root: bool,
    /// Whose principal the parent gives the hooks.
    pub(crate) caller: HookCaller,
}

/// What a `judge` says besides the result's bytes.
pub(super) struct Told<'a> {
    pub(super) kind: SiteKind,
    pub(super) media_type: &'a str,
    pub(super) answer: Option<&'a HttpAnswer>,
    pub(super) code: Option<&'a str>,
    pub(super) ticket: Option<u64>,
}

impl Asking {
    /// The verdict on `bytes`; a verdict that comes after `deadline` is late, whatever it says.
    pub(super) fn judge(
        &self,
        route: &str,
        told: Told<'_>,
        bytes: &[u8],
        deadline: Instant,
    ) -> Result<(), InvokeError> {
        in_time(deadline)?;
        let head = |id| {
            let head = JudgeHead {
                id,
                route: route.to_string(),
                root: self.root,
                kind: told.kind,
                media_type: told.media_type.to_string(),
                status: told.answer.map(|a| a.status),
                headers: told.answer.map(|a| a.headers.clone()),
                location: told.answer.and_then(|a| a.location.clone()),
                code: told.code.map(str::to_string),
                caller: self.caller.clone(),
                left_ms: left_ms(deadline),
                ticket: told.ticket,
            };
            encode_judge(&head, bytes)
        };
        let answer = crate::frames::ask_site(FrameType::Judge, &head, bytes).map_err(lost)?;
        let verdict = read_judge_answer(answer).map_err(lost)?;
        in_time(deadline)?;
        match verdict {
            Verdict::Accepted => Ok(()),
            Verdict::Refused => Err(refused()),
            Verdict::Failed => Err(check_failed()),
            Verdict::Late => Err(InvokeError::Timeout),
        }
    }

    /// What the parent's preparations give the call of `route`; they are shown no input.
    pub(super) fn prepare(&self, route: &str, deadline: Instant) -> Result<(Option<Vec<u8>>, Prepared), InvokeError> {
        in_time(deadline)?;
        let head = |id| {
            let caller = self.caller.clone();
            let head =
                PrepareHead { id, route: route.to_string(), root: self.root, caller, left_ms: left_ms(deadline) };
            encode_prepare(&head, &[])
        };
        let answer = crate::frames::ask_site(FrameType::Prepare, &head, &[]).map_err(lost)?;
        let verdict = read_prepare_answer(answer).map_err(lost)?;
        in_time(deadline)?;
        match verdict {
            PrepareVerdict::Accepted { input, max_bytes, ticket } => {
                Ok((input, Prepared { max_bytes, accept: Vec::new(), ticket: Some(ticket) }))
            }
            PrepareVerdict::Refused => Err(refused()),
            PrepareVerdict::Failed => Err(check_failed()),
            PrepareVerdict::Late => Err(InvokeError::Timeout),
            PrepareVerdict::TooLarge => Err(input_too_large()),
            PrepareVerdict::Fault(kind) => Err(kind.refusal()),
        }
    }
}

/// What is left of the frame's time, which the parent holds its hooks to.
fn left_ms(deadline: Instant) -> u64 {
    u64::try_from(deadline.saturating_duration_since(Instant::now()).as_millis()).unwrap_or(u64::MAX)
}

/// No verdict came: the frame error names no part of a result.
fn lost(e: FrameError) -> InvokeError {
    tracing::warn!(target: crate::telemetry::facade::TARGET_WORKER, "the site checks gave no verdict: {e}");
    check_failed()
}
