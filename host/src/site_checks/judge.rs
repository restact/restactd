//! What a check is shown of one frame's result and what its verdict becomes (ADR-0221 D4, D5, D7, D10).

use std::any::Any;
use std::borrow::Cow;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::asking::{Asking, Told};
use super::prepare::Prepared;
use super::registry::{Covering, SiteRegistry, Stage};
use super::{
    AcceptFn, Answer, Registration, SiteKind, SiteResult, Skip, CHECK_FAILED_DETAIL, RAISED_DETAIL, REFUSED_DETAIL,
    RESULT_REFUSED_CODE,
};
use crate::http_verb::frame::HttpAnswer;
use crate::store::Attrs;
use crate::wasm_exec::{without_leading_slash, InvokeError};
use crate::Principal;

const ERROR_MEDIA_TYPE: &str = "text/plain; charset=utf-8";
const MAX_JSON_DEPTH: usize = 64;
/// How long the checks of one stored read, or of one listing page, have before the site's extra time.
const STORED_TIME: Duration = Duration::from_millis(2_000);
/// How long the checks of one event have; the site's extra time is not for events.
const EVENT_TIME: Duration = Duration::from_millis(2_000);
/// The codes of a verb's own that a prepared route keeps.
const KEPT_CODES: [&str; 4] = ["invalid-input", "forbidden", "not-found", "conflict"];

pub(crate) fn refused() -> InvokeError {
    InvokeError::Refused { code: RESULT_REFUSED_CODE.to_string(), detail: REFUSED_DETAIL.to_string() }
}

/// When hooks on stored values that start now must be done.
fn stored_deadline(request: Option<Instant>, extra: Duration) -> Instant {
    let end = Instant::now() + STORED_TIME + extra;
    request.map_or(end, |request| request.min(end))
}

pub(super) fn check_failed() -> InvokeError {
    InvokeError::Internal(CHECK_FAILED_DETAIL.to_string())
}

/// A verdict given after the deadline is dropped, whatever it says.
pub(super) fn in_time(deadline: Instant) -> Result<(), InvokeError> {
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
        E::Forbidden(m) | E::PropertyForbidden(m) => ("forbidden", m.into()),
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

/// The table's own spelling of a code only the server attests, so none of a verb's text passes for one.
pub(crate) fn server_code(code: &str) -> Option<&'static str> {
    if code == RESULT_REFUSED_CODE {
        return Some(RESULT_REFUSED_CODE);
    }
    crate::http_util::CODES.iter().find(|row| row.0 == code && !row.2).map(|row| row.0)
}

/// The verb's own code and text would let it answer anything, so a prepared route sends fixed text (ADR-0221 D6).
/// `e` has passed the code gate; `forged` is the code the gate took from the verb.
fn prepared_error(e: InvokeError, forged: Option<&'static str>) -> InvokeError {
    let Some((code, _)) = shown(&e) else { return e };
    let server = server_code(code).filter(|c| *c != "script-error");
    let code = server.or_else(|| KEPT_CODES.into_iter().find(|kept| *kept == code)).unwrap_or("invalid-input");
    let detail = if code == RESULT_REFUSED_CODE { REFUSED_DETAIL } else { RAISED_DETAIL };
    match e {
        InvokeError::VerbFailed(mut failure) => {
            failure.answer_as(code, detail);
            InvokeError::VerbFailed(failure)
        }
        InvokeError::ScriptLimit { limit, .. } => InvokeError::ScriptLimit { limit, detail: detail.to_string() },
        // Not a guest error, so the gate cannot put an earlier detail of the same code in its place.
        _ if server.is_some() => InvokeError::Refused { code: code.to_string(), detail: detail.to_string() },
        _ => InvokeError::Guest {
            code: code.to_string(),
            message: forged.map_or_else(
                || detail.to_string(),
                |forged| format!("the verb returned `{forged}`, a code only the server attests"),
            ),
        },
    }
}

/// What a body is judged as; a response shows its status and header fields beside it.
#[derive(Clone, Copy)]
enum Shape<'a> {
    Function,
    Object,
    Response(&'a HttpAnswer),
    /// Its name, which the body does not hold.
    Event(&'a str),
    Action,
}

impl Shape<'_> {
    fn kind(self) -> SiteKind {
        match self {
            Self::Function => SiteKind::Function,
            Self::Object => SiteKind::Object,
            Self::Response(_) => SiteKind::Response,
            Self::Event(_) => SiteKind::Event,
            Self::Action => SiteKind::Action,
        }
    }
}

/// The checks covering one call.
pub(crate) struct Judge<'a> {
    pub(crate) covering: Covering<'a>,
    /// Without a leading slash, never re-joined.
    pub(crate) route: &'a str,
    /// The request's own principal, also below a `runs_as=owner` verb; a preparation reads with its permissions.
    pub(crate) caller: &'a Principal,
    /// Who sent the webhook delivery this call serves: the caller a check sees instead (ADR-0221 D5).
    pub(crate) sender: Option<&'a Principal>,
    /// Set in an isolation worker, whose hooks are in the parent: each verdict is asked for there.
    pub(crate) asking: Option<Asking>,
}

impl<'a> Judge<'a> {
    /// The checks on an event of `topic` for the subscriber `caller`, `None` when no check judges it. A topic has no
    /// verb, so only `under` scopes reach it.
    pub(crate) fn of_event(checks: &'a SiteRegistry, topic: &'a str, caller: &'a Principal) -> Option<Self> {
        let route = without_leading_slash(topic);
        let covering = checks.covering_under(route)?;
        covering.hooks(SiteKind::Event, Some(Skip::Events)).next()?;
        Some(Self { covering, route, caller, sender: None, asking: None })
    }

    /// Whether the event `name` with `data`, the payload as sent, may go to the subscriber. A refusal, a failure and
    /// a late verdict all say no.
    pub(crate) fn event(&self, name: &str, data: &[u8]) -> bool {
        let deadline = Instant::now() + EVENT_TIME;
        let skip = Some(Skip::Events);
        match self.body(Shape::Event(name), skip, data, "application/json", deadline, Vec::new()) {
            Ok(()) => true,
            Err(InvokeError::Timeout) => {
                tracing::warn!(target: crate::telemetry::facade::TARGET_INVOKE, "a site check was late for an event");
                false
            }
            // The judge logged its refusal or its failure.
            Err(_) => false,
        }
    }

    /// What the frame answers for its error `e`. One that no check refuses stays `e`, but on a prepared route.
    pub(crate) fn raised(&self, e: InvokeError, forged: Option<&'static str>, deadline: Instant) -> InvokeError {
        let Some((code, message)) = shown(&e) else { return e };
        match (self.error(code, &message, deadline), e) {
            (Ok(()), e) if self.covering.prepares() => prepared_error(e, forged),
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
        prepared: Prepared,
    ) -> Result<(), InvokeError> {
        // Before anything is parsed: this bounds what one result costs the hooks.
        if bytes.len() > crate::MAX_REQUEST_BODY_BYTES {
            return Err(check_failed());
        }
        in_time(deadline)?;
        if prepared.max_bytes.is_some_and(|n| bytes.len() > n) {
            return Err(refused());
        }
        let media_type = crate::invoke::served_media_type(media_type);
        if let Some(asking) = &self.asking {
            let kind = SiteKind::Function;
            let told = Told { kind, media_type, answer: None, code: None, ticket: prepared.ticket };
            return asking.judge(self.route, told, bytes, deadline);
        }
        self.body(Shape::Function, None, bytes, media_type, deadline, prepared.accept)
    }

    /// `Err` is what the caller gets instead of an HTTP verb's answer; `Ok(false)` when no check covers it.
    pub(crate) fn response(
        &self,
        bytes: &[u8],
        media_type: Option<&str>,
        answer: &HttpAnswer,
        deadline: Instant,
    ) -> Result<bool, InvokeError> {
        self.skippable(Shape::Response(answer), Skip::Responses, bytes, media_type, deadline)
    }

    /// As [`Self::response`], for the answer of an action that is not an HTTP verb.
    pub(crate) fn action(
        &self,
        bytes: &[u8],
        media_type: Option<&str>,
        deadline: Instant,
    ) -> Result<bool, InvokeError> {
        self.skippable(Shape::Action, Skip::Actions, bytes, media_type, deadline)
    }

    /// An answer that a check may leave out by name.
    fn skippable(
        &self,
        shape: Shape<'_>,
        skip: Skip,
        bytes: &[u8],
        media_type: Option<&str>,
        deadline: Instant,
    ) -> Result<bool, InvokeError> {
        if self.covering.hooks(shape.kind(), Some(skip)).next().is_none() {
            return Ok(false);
        }
        if bytes.len() > crate::MAX_REQUEST_BODY_BYTES {
            return Err(check_failed());
        }
        in_time(deadline)?;
        let media_type = crate::invoke::served_media_type(media_type);
        if let Some(asking) = &self.asking {
            let answer = match shape {
                Shape::Response(answer) => Some(answer),
                _ => None,
            };
            let told = Told { kind: shape.kind(), media_type, answer, code: None, ticket: None };
            asking.judge(self.route, told, bytes, deadline)?;
            return Ok(true);
        }
        self.body(shape, Some(skip), bytes, media_type, deadline, Vec::new())?;
        Ok(true)
    }

    /// `Err` is what the reader gets instead of a stored object. The store bounds its size, not the cap on a result.
    pub(crate) fn stored_read(&self, bytes: &[u8], media_type: &str) -> Result<(), InvokeError> {
        // Storage runs no predicate, so a read that a preparation covers gives nothing.
        if self.covering.prepares() {
            return Err(refused());
        }
        let skip = Some(Skip::Objects);
        if self.covering.hooks(SiteKind::Object, skip).next().is_none() {
            return Ok(());
        }
        let deadline = stored_deadline(crate::wasm_exec::request_deadline(), self.covering.extra());
        let media_type = crate::invoke::served_media_type(Some(media_type));
        self.body(Shape::Object, skip, bytes, media_type, deadline, Vec::new())
    }

    /// The caller a check sees.
    fn seen_caller(&self) -> &Principal {
        self.sender.unwrap_or(self.caller)
    }

    /// Parse a body as its type says and put it to the checks.
    fn body(
        &self,
        shape: Shape<'_>,
        skip: Option<Skip>,
        bytes: &[u8],
        media_type: &str,
        deadline: Instant,
        accepts: Vec<(usize, AcceptFn)>,
    ) -> Result<(), InvokeError> {
        let kind = shape.kind();
        let (answer, name) = match shape {
            Shape::Response(answer) => (Some(answer), None),
            Shape::Event(name) => (None, Some(name)),
            Shape::Function | Shape::Object | Shape::Action => (None, None),
        };
        let (json, utf8) = classify(media_type);
        // A response or an action with no body has no value and no text of its own, whatever its type says.
        let bare = matches!(kind, SiteKind::Response | SiteKind::Action) && bytes.is_empty();
        let value = if json && !bare { parse(bytes) } else { None };
        in_time(deadline)?;
        // A reader could parse what the strict parser does not, so it is refused unseen.
        if json && !bare && value.is_none() {
            tracing::debug!(target: crate::telemetry::facade::TARGET_INVOKE, "a value no check can parse is refused");
            return Err(refused());
        }
        let text = if utf8 && !bare { std::str::from_utf8(bytes).ok() } else { None };
        let mut strings = text.map(|text| {
            let Some(value) = &value else { return vec![text] };
            let mut found = Vec::new();
            decoded(value, &mut found);
            found
        });
        // The header values, then the name that an encoded `filename*` hides from a search of them.
        let file_name = answer.and_then(|a| {
            let disposition = a.headers.iter().find(|(name, _)| name == "content-disposition")?;
            crate::http_verb::response::encoded_filename(&disposition.1)
        });
        if bare {
            strings = Some(Vec::new());
        }
        if let (Some(found), Some(name)) = (&mut strings, name) {
            found.insert(0, name);
        }
        if let (Some(found), Some(a)) = (&mut strings, answer) {
            found.extend(a.headers.iter().map(|(_, value)| value.as_str()));
            found.extend(file_name.as_deref());
        }
        let result = SiteResult {
            kind,
            bytes,
            media_type,
            value: value.as_ref(),
            strings: strings.as_deref(),
            code: None,
            message: None,
            name,
            status: answer.map(|a| a.status),
            headers: answer.map(|a| a.headers.as_slice()),
            route: self.route,
            caller: self.seen_caller(),
            deadline,
        };
        self.run(&result, skip, accepts)
    }

    /// `Err` is what the caller gets instead of the error.
    pub(crate) fn error(&self, code: &str, message: &str, deadline: Instant) -> Result<(), InvokeError> {
        let skip = Some(Skip::Errors);
        if self.covering.hooks(SiteKind::Error, skip).next().is_none() {
            return Ok(());
        }
        if message.len() > crate::MAX_REQUEST_BODY_BYTES {
            return Err(check_failed());
        }
        in_time(deadline)?;
        if let Some(asking) = &self.asking {
            let told = Told {
                kind: SiteKind::Error,
                media_type: ERROR_MEDIA_TYPE,
                answer: None,
                code: Some(code),
                ticket: None,
            };
            return asking.judge(self.route, told, message.as_bytes(), deadline);
        }
        let result = SiteResult {
            kind: SiteKind::Error,
            bytes: message.as_bytes(),
            media_type: ERROR_MEDIA_TYPE,
            value: None,
            strings: Some(&[code, message]),
            code: Some(code),
            message: Some(message),
            name: None,
            status: None,
            headers: None,
            route: self.route,
            caller: self.seen_caller(),
            deadline,
        };
        self.run(&result, skip, Vec::new())
    }

    /// Every covering check and predicate in order, up to the first that does not accept. No lock is held here.
    fn run(
        &self,
        result: &SiteResult<'_>,
        skip: Option<Skip>,
        mut accepts: Vec<(usize, AcceptFn)>,
    ) -> Result<(), InvokeError> {
        for (index, rule, stage) in self.covering.hooks(result.kind, skip) {
            in_time(result.deadline)?;
            let said = match stage {
                Stage::Check(check) => catch_unwind(AssertUnwindSafe(|| check(result))),
                Stage::Predicate => {
                    // Fails closed: an answer a preparation covers is never passed on without its predicate.
                    let at = accepts.iter().position(|(i, _)| *i == index).ok_or_else(check_failed)?;
                    let (_, accept) = accepts.swap_remove(at);
                    let value = result.value.ok_or_else(refused)?;
                    let answer = Answer { value, deadline: result.deadline };
                    catch_unwind(AssertUnwindSafe(move || accept(&answer)))
                }
            };
            // Logged before the clock is read, which would otherwise hide the failure.
            let failure = match &said {
                Ok(Ok(_)) => None,
                Ok(Err(text)) => Some(text.as_str()),
                Err(panic) => Some(panic_text(panic.as_ref())),
            };
            if let Some(text) = failure {
                log_failure(rule, index, text);
            }
            in_time(result.deadline)?;
            match said {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    log_refusal(rule, index, "result");
                    return Err(refused());
                }
                _ => return Err(check_failed()),
            }
        }
        Ok(())
    }
}

/// What a listing page does with a judged row.
pub(crate) enum RowVerdict {
    Show,
    /// Listed without its values, or left out of a filtered page.
    Withhold,
    /// The page's hook time ran out on it: the next page starts with it.
    EndPage,
}

/// The checks on the rows of one listing page that filters on or returns values.
pub(crate) struct PageChecks<'a> {
    registry: &'a SiteRegistry,
    caller: &'a Principal,
    /// When the request ends.
    request: Option<Instant>,
    /// The page's one hook deadline, set by its first judged row.
    end: Option<Instant>,
}

impl<'a> PageChecks<'a> {
    pub(crate) fn new(registry: &'a SiteRegistry, caller: &'a Principal, request: Option<Instant>) -> Self {
        Self { registry, caller, request, end: None }
    }

    /// When the hooks' time ends, kept to be put back where the rows that started it are dropped.
    pub(crate) fn end(&self) -> Option<Instant> {
        self.end
    }

    pub(crate) fn rewind_end(&mut self, end: Option<Instant>) {
        self.end = end;
    }

    /// Whether the page's hook time is spent.
    pub(crate) fn spent(&self) -> bool {
        self.end.is_some_and(|end| Instant::now() >= end)
    }

    /// What rules the row whose route is `<path>:get`; `None` lists it as an unchecked server does.
    pub(crate) fn row<'r>(&self, route: &'r str) -> Option<Judge<'r>>
    where
        'a: 'r,
    {
        let covering = self.registry.covering(route, false)?;
        let judged = covering.hooks(SiteKind::Object, Some(Skip::Listings)).next().is_some();
        let judge = Judge { covering, route, caller: self.caller, sender: None, asking: None };
        (judge.covering.prepares() || judged).then_some(judge)
    }

    /// Puts `members`, all that the caller reads on the row, to the checks; `None` is a row past the size bound of
    /// a read.
    pub(crate) fn judge_row(&mut self, judge: &Judge<'_>, members: Option<&Attrs>, page_full: bool) -> RowVerdict {
        if judge.covering.prepares() {
            tracing::debug!(target: crate::telemetry::facade::TARGET_INVOKE, "a preparation withholds a listed row");
            return RowVerdict::Withhold;
        }
        let Some(members) = members else {
            tracing::debug!(target: crate::telemetry::facade::TARGET_INVOKE, "a listed row is too large to judge");
            return RowVerdict::Withhold;
        };
        let first = self.end.is_none();
        let extra = judge.covering.extra();
        let deadline = *self.end.get_or_insert_with(|| stored_deadline(self.request, extra));
        // The bytes a plain read of these members sends.
        let Ok(bytes) = serde_json::to_vec(members) else {
            tracing::debug!(target: crate::telemetry::facade::TARGET_INVOKE, "a listed row cannot be serialized");
            return RowVerdict::Withhold;
        };
        let skip = Some(Skip::Listings);
        match judge.body(Shape::Object, skip, &bytes, "application/json", deadline, Vec::new()) {
            Ok(()) => RowVerdict::Show,
            // Only the row a page must get past is withheld as late, so that no other is lost to its time.
            Err(InvokeError::Timeout) if !first || page_full => RowVerdict::EndPage,
            Err(InvokeError::Timeout) => {
                tracing::warn!(target: crate::telemetry::facade::TARGET_INVOKE, "a site check was late for a listed row");
                RowVerdict::Withhold
            }
            // The judge logged its refusal or its failure.
            Err(_) => RowVerdict::Withhold,
        }
    }
}

/// The hook's own words go to the operator's log alone, escaped.
pub(super) fn log_failure(rule: &Registration, index: usize, text: &str) {
    let name = rule.name(index);
    let text = crate::failure::log_safe(text);
    tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, "{name} failed: {text}");
}

/// Names the registration and nothing of what it saw.
pub(super) fn log_refusal(rule: &Registration, index: usize, what: &str) {
    let name = rule.name(index);
    tracing::debug!(target: crate::telemetry::facade::TARGET_INVOKE, "{name} refused a {what}");
}

pub(super) fn panic_text(panic: &(dyn Any + Send)) -> &str {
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

/// The one type a prepared function may declare: `application/json`, alone or with an unquoted `charset=utf-8`.
/// Callers receive the type and a predicate never sees it, so any other parameter could carry text past the rule.
pub(super) fn preparable(media_type: &str) -> bool {
    let is = |part: &str, what: &str| part.trim_matches([' ', '\t']).eq_ignore_ascii_case(what);
    match media_type.split_once(';') {
        None => is(media_type, "application/json"),
        Some((essence, parameter)) => is(essence, "application/json") && is(parameter, "charset=utf-8"),
    }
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
