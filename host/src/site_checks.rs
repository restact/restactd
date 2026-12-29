//! Rules an embedding application registers on [`HostBuilder`](crate::HostBuilder) for what leaves an address
//! (ADR-0221). No verb, upload or policy change can add, replace or remove one.

use std::fmt::Display;
use std::sync::Arc;
use std::time::Instant;

use crate::wasm_exec::{ExecCtx, InvokeError};
use crate::Principal;

pub(crate) mod asking;
pub(crate) mod judge;
pub(crate) mod parent;
pub(crate) mod prepare;
pub(crate) mod registry;

/// Attested by the server alone while a registration exists (ADR-0221 D8).
pub(crate) const RESULT_REFUSED_CODE: &str = "result-refused";
pub(crate) const REFUSED_DETAIL: &str = "the site's rules refused this result";
pub(crate) const CHECK_FAILED_DETAIL: &str = "the server could not check this result";
/// All a prepared route says of an error its verb raised (ADR-0221 D6).
const RAISED_DETAIL: &str = "the verb raised an error";
const INPUT_TOO_LARGE_DETAIL: &str = "the input the server prepared is larger than a request may be";

type CheckFn = Arc<dyn Fn(&SiteResult<'_>) -> Result<bool, String> + Send + Sync>;
type PrepareFn = Arc<dyn Fn(&mut PrepareCall<'_>) -> Result<Option<Preparation>, String> + Send + Sync>;
type AcceptFn = Box<dyn FnOnce(&Answer<'_>) -> Result<bool, String> + Send>;

/// One entry of the builder's list, as written.
#[derive(Clone)]
pub(crate) struct Registration {
    scope: Scope,
    revision: String,
    hook: Registered,
}

#[derive(Clone)]
enum Registered {
    Check(Hook),
    Prepare(PrepareFn),
}

impl Registration {
    pub(crate) fn check(scope: Scope, revision: String, hook: Hook) -> Self {
        Self { scope, revision, hook: Registered::Check(hook) }
    }

    pub(crate) fn prepare<F, P>(route: String, revision: String, prepare: F) -> Self
    where
        F: Fn(&mut PrepareCall<'_>) -> P + Send + Sync + 'static,
        P: IntoPreparation,
    {
        let prepare: PrepareFn = Arc::new(move |call| sealed::IntoPreparation::preparation(prepare(call)));
        Self { scope: Scope::route(route), revision, hook: Registered::Prepare(prepare) }
    }
}

/// The addresses a rule covers. It follows the address that was called, whichever definition answers there.
///
/// Write object paths without the `/act` prefix of the URL: `club` covers `/act/club`, and `act/club` covers
/// `/act/act/club`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    subtree: bool,
    at: String,
}

impl Scope {
    /// One verb name at a path and at every address below it: `Scope::route("club/rules:pick")`.
    pub fn route(route: impl Into<String>) -> Self {
        Self { subtree: false, at: route.into() }
    }

    /// Everything at a path and below: `Scope::under("club/rules")`. `"/"` is the whole site.
    pub fn under(path: impl Into<String>) -> Self {
        Self { subtree: true, at: path.into() }
    }
}

/// A check and the kinds of result it leaves out. A plain function converts into one.
#[derive(Clone)]
pub struct Hook {
    check: CheckFn,
    skips: Vec<Skip>,
}

impl Hook {
    /// `true` accepts and `false` refuses. `Err` and a panic are a failure of the check: the caller gets a fixed 500 and the
    /// text goes to the log.
    pub fn new<F, V>(check: F) -> Self
    where
        F: Fn(&SiteResult<'_>) -> V + Send + Sync + 'static,
        V: Verdict,
    {
        Self { check: Arc::new(move |result| sealed::Verdict::verdict(check(result))), skips: Vec::new() }
    }

    /// Leave these kinds unchecked. Whoever can deploy at, below or above the scope can then return such a result with
    /// anything in it.
    pub fn skip(mut self, kinds: impl IntoIterator<Item = Skip>) -> Self {
        for kind in kinds {
            if !self.skips.contains(&kind) {
                self.skips.push(kind);
            }
        }
        self
    }
}

impl<F, V> From<F> for Hook
where
    F: Fn(&SiteResult<'_>) -> V + Send + Sync + 'static,
    V: Verdict,
{
    fn from(check: F) -> Self {
        Self::new(check)
    }
}

/// A kind of result a check can leave out. Functions cannot be skipped.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Skip {
    /// The errors a verb raises or passes on.
    Errors,
    /// Stored objects, as a plain read gives them.
    Objects,
    /// The stored values a listing returns or filters on.
    Listings,
    /// What an HTTP verb answers: body, status and header fields.
    Responses,
    /// The answers of actions that are not HTTP verbs.
    Actions,
    /// The events sent to clients.
    Events,
}

/// What a result is.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SiteKind {
    /// A function's answer.
    Function,
    /// An error a verb raised or passed on.
    Error,
    /// A stored object, as a plain read gives it, or its readable members as a listing gives them. Its route is
    /// `<path>:get`.
    Object,
    /// What an HTTP verb answers: body, status and header fields.
    Response,
    /// An event, as a stream is about to send it to one subscriber. Its route is the topic's path.
    Event,
    /// The answer of an action that is not an HTTP verb.
    Action,
}

/// One result, as the server is about to pass it on.
pub struct SiteResult<'a> {
    kind: SiteKind,
    bytes: &'a [u8],
    media_type: &'a str,
    value: Option<&'a serde_json::Value>,
    strings: Option<&'a [&'a str]>,
    code: Option<&'a str>,
    message: Option<&'a str>,
    name: Option<&'a str>,
    status: Option<u16>,
    headers: Option<&'a [(String, String)]>,
    route: &'a str,
    caller: &'a Principal,
    deadline: Instant,
}

impl<'a> SiteResult<'a> {
    /// What this result is.
    pub fn kind(&self) -> SiteKind {
        self.kind
    }

    /// The raw bytes; an error's message.
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The type the server sends; `application/octet-stream` for a missing or illegal one.
    pub fn media_type(&self) -> &str {
        self.media_type
    }

    /// The parsed value of `application/json`, `text/json` or a `+json` type, else `None`.
    pub fn value(&self) -> Option<&serde_json::Value> {
        self.value
    }

    /// Its text: decoded JSON strings and member names, an error's code and message, or a text body as written, with HTML
    /// and XML character references not decoded. `None` when the body is not UTF-8 or declares another charset: decide what
    /// to do with such a result. An event's name comes first, before the strings of its payload.
    ///
    /// A response then adds its header values in order, and the decoded name of an encoded `filename*`. With no body it
    /// holds those alone.
    ///
    /// JSON text is listed depth first, each name before its value, with members in name order.
    pub fn strings(&self) -> Option<&[&str]> {
        self.strings
    }

    /// An error's code and message, else `None`.
    pub fn code(&self) -> Option<&str> {
        self.code
    }

    /// An error's code and message, else `None`.
    pub fn message(&self) -> Option<&str> {
        self.message
    }

    /// An event's name, else `None`.
    pub fn name(&self) -> Option<&str> {
        self.name
    }

    /// An HTTP verb's status, else `None`.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// The header fields an HTTP verb set, names in lower case, in the order set, with the values that are sent, else
    /// `None`. `Content-Type` is only in [`media_type`](Self::media_type).
    pub fn headers(&self) -> Option<&[(String, String)]> {
        self.headers
    }

    /// The address that was called, without a leading slash; for an event, the topic's path.
    pub fn route(&self) -> &str {
        self.route
    }

    /// The caller who started the request, with the real subject and claims, also below a verb that runs as its owner. For a
    /// schedule, a subscription or a lifecycle hook, its registrant. For an event, the subscriber. Keep it out of messages
    /// and prepared input.
    pub fn caller(&self) -> &Principal {
        self.caller
    }

    /// When this call's time ends. A verdict given later is dropped.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
}

/// One call to prepare.
pub struct PrepareCall<'a> {
    route: &'a str,
    caller: &'a Principal,
    deadline: Instant,
    exec: &'a ExecCtx,
    reading: Reading,
}

/// What became of a preparation's one read. It is kept here, so what the hook does afterwards cannot change it.
enum Reading {
    Unused,
    Done,
    /// The call's answer.
    Failed(InvokeError),
    /// Asked again after a read that worked: the hook's own fault.
    Twice,
}

impl PrepareCall<'_> {
    /// The address that was called, without a leading slash.
    pub fn route(&self) -> &str {
        self.route
    }

    /// The caller who started the request, with the real subject and claims.
    pub fn caller(&self) -> &Principal {
        self.caller
    }

    /// When this call's time ends.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Read one member of one stored object with the caller's own permissions, at most once per call. `owner` is the subject
    /// that must own the object. A member that is missing, not readable or on an object of another owner refuses the call,
    /// whatever this hook does next, and the error does not say which. So does a `path` with a leading slash. A second read is
    /// a failure of the hook.
    pub fn read(&mut self, path: &str, member: &str, owner: &str) -> Result<serde_json::Value, ReadRefused> {
        const REFUSED: ReadRefused = ReadRefused { _private: () };
        match self.reading {
            Reading::Unused => {}
            Reading::Failed(_) => return Err(REFUSED),
            Reading::Done | Reading::Twice => {
                self.reading = Reading::Twice;
                return Err(REFUSED);
            }
        }
        // Set first: a read that unwinds has failed, even if the hook catches it.
        self.reading = Reading::Failed(judge::check_failed());
        match self.exec.site_read(path, member, owner, self.caller) {
            Ok(value) => {
                self.reading = Reading::Done;
                Ok(value)
            }
            Err(e) => {
                self.reading = Reading::Failed(e);
                Err(REFUSED)
            }
        }
    }
}

/// The read decided the call. Return with `?`.
#[derive(Debug)]
pub struct ReadRefused {
    _private: (),
}

impl Display for ReadRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the read refused this call")
    }
}

impl std::error::Error for ReadRefused {}

/// What a preparation gives one call.
pub struct Preparation {
    accept: AcceptFn,
    input: Option<serde_json::Value>,
    max_bytes: Option<usize>,
}

impl Preparation {
    /// Judge the function's parsed answer. Raised errors do not come here.
    pub fn accept<F, V>(accept: F) -> Self
    where
        F: FnOnce(&Answer<'_>) -> V + Send + 'static,
        V: Verdict,
    {
        Self { accept: Box::new(move |answer| sealed::Verdict::verdict(accept(answer))), input: None, max_bytes: None }
    }

    /// Replace the caller's input. `Value::Null` is the input `null`. Without this the caller's bytes stay.
    pub fn input(mut self, input: serde_json::Value) -> Self {
        self.input = Some(input);
        self
    }

    /// Refuse an answer of more than `n` raw bytes. 0 is a failure of the hook.
    pub fn max_bytes(mut self, n: usize) -> Self {
        self.max_bytes = Some(n);
        self
    }
}

/// The function's parsed answer, for a preparation's predicate.
pub struct Answer<'a> {
    value: &'a serde_json::Value,
    deadline: Instant,
}

impl Answer<'_> {
    /// The function's answer, parsed.
    pub fn value(&self) -> &serde_json::Value {
        self.value
    }

    /// When this call's time ends. A verdict given later is dropped.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
}

/// Sealed. `bool`, or `Result<bool, E>` with `E: Display`.
pub trait Verdict: sealed::Verdict {}

impl Verdict for bool {}
impl<E: Display> Verdict for Result<bool, E> {}

/// Sealed. `Option<Preparation>`, or a `Result` of one with `E: Display`.
pub trait IntoPreparation: sealed::IntoPreparation {}

impl IntoPreparation for Option<Preparation> {}
impl<E: Display> IntoPreparation for Result<Option<Preparation>, E> {}

mod sealed {
    use std::fmt::Display;

    use super::Preparation;

    pub trait Verdict {
        fn verdict(self) -> Result<bool, String>;
    }

    impl Verdict for bool {
        fn verdict(self) -> Result<bool, String> {
            Ok(self)
        }
    }

    impl<E: Display> Verdict for Result<bool, E> {
        fn verdict(self) -> Result<bool, String> {
            self.map_err(|e| e.to_string())
        }
    }

    pub trait IntoPreparation {
        fn preparation(self) -> Result<Option<Preparation>, String>;
    }

    impl IntoPreparation for Option<Preparation> {
        fn preparation(self) -> Result<Option<Preparation>, String> {
            Ok(self)
        }
    }

    impl<E: Display> IntoPreparation for Result<Option<Preparation>, E> {
        fn preparation(self) -> Result<Option<Preparation>, String> {
            self.map_err(|e| e.to_string())
        }
    }
}
