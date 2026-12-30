//! What a failed verb's runtime said, and the fixed words every caller gets instead (ADR-0214).

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::wasm_exec::CallLimit;

/// The `detail` of each way a verb can fail outside its own error. They name nothing about the verb.
pub(crate) const TRAP_DETAIL: &str = "a verb stopped with a trap";
pub(crate) const SCRIPT_ERROR_DETAIL: &str = "a script raised an error that it did not handle";
/// A fault of the host's that shares the `trap` code: nothing the verb did.
pub(crate) const HOST_FAULT_DETAIL: &str = "the host could not run the verb";

/// The most of a runtime's text that is kept, in bytes.
pub(crate) const TEXT_MAX_BYTES: usize = 4096;
/// The most of a worker's route that is kept. A longer one is dropped, not cut, since a cut route
/// could name another verb.
pub(crate) const ROUTE_MAX_BYTES: usize = 16 * 1024;
/// A SHA-256 in hex.
pub(crate) const CODE_SHA_MAX_BYTES: usize = 64;
/// The longest owner a failure carries. A longer one is dropped, so lent text then has no reader.
pub(crate) const OWNER_MAX_BYTES: usize = 4096;

/// How a verb's run failed, when it did not return an error of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailureKind {
    Trap,
    ScriptError,
}

impl FailureKind {
    pub(crate) fn code(self) -> &'static str {
        match self {
            FailureKind::Trap => "trap",
            FailureKind::ScriptError => "script-error",
        }
    }

    pub(crate) fn detail(self) -> &'static str {
        match self {
            FailureKind::Trap => TRAP_DETAIL,
            FailureKind::ScriptError => SCRIPT_ERROR_DETAIL,
        }
    }

    pub(crate) fn of_code(code: &str) -> Option<Self> {
        [FailureKind::Trap, FailureKind::ScriptError].into_iter().find(|k| k.code() == code)
    }
}

/// The language a script verb's error text is read as.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Language {
    JavaScript,
    /// `user_lines` is the length of the verb's own source: frames past it are the runner's.
    Python {
        user_lines: u32,
    },
}

impl Language {
    pub(crate) fn of(media_type: &str, source: &[u8]) -> Self {
        if media_type != "text/x-python" {
            return Language::JavaScript;
        }
        let newlines = source.iter().filter(|b| **b == b'\n').count();
        let open_line = usize::from(!source.is_empty() && !source.ends_with(b"\n"));
        Language::Python { user_lines: u32::try_from(newlines + open_line).unwrap_or(u32::MAX) }
    }
}

/// One stack frame; lines and columns count from 1.
#[derive(Clone, Debug, Default)]
pub(crate) struct Frame {
    pub(crate) name: Option<String>,
    pub(crate) line: u32,
    pub(crate) column: Option<u32>,
}

/// What the host reads out of a runner's error text.
#[derive(Debug, Default)]
pub(crate) struct Parsed {
    pub(crate) message: String,
    pub(crate) position: Option<(u32, Option<u32>)>,
    /// Innermost first.
    pub(crate) frames: Vec<Frame>,
}

/// The most stack frames kept.
pub(crate) const FRAMES_MAX: usize = 32;
/// The most of a frame's name kept, in bytes.
pub(crate) const NAME_MAX_BYTES: usize = 128;
/// How far into a Python traceback the message is looked for, in bytes.
const TRACEBACK_WALK_BYTES: usize = 64 * 1024;
const UNREADABLE: &str = "the error text could not be read";

/// A line or column number: they count from 1.
fn number(text: &str) -> Option<u32> {
    text.parse().ok().filter(|n| *n > 0)
}

fn frame(name: Option<&str>, line: u32, column: Option<u32>) -> Frame {
    Frame { name: name.filter(|n| !n.is_empty()).map(|n| bounded(n, NAME_MAX_BYTES)), line, column }
}

/// The message, and frames given innermost first; the position is the innermost one's.
fn parsed(message: &str, frames: VecDeque<Frame>) -> Parsed {
    Parsed {
        message: bounded(message, TEXT_MAX_BYTES),
        position: frames.front().map(|f| (f.line, f.column)),
        frames: frames.into(),
    }
}

/// What follows `    at `: `NAME (eval_script:L:C)` or `eval_script:L:C`. Frames of native code and of
/// other sources are left out.
fn javascript_frame(rest: &str) -> Option<Frame> {
    let (name, location) = match rest.strip_suffix(')').and_then(|r| r.rsplit_once(" (")) {
        Some((name, location)) => (Some(name), location),
        None => (None, rest),
    };
    let (line, column) = location.strip_prefix("eval_script:")?.split_once(':')?;
    Some(frame(name, number(line)?, Some(number(column)?)))
}

/// A QuickJS error text: the message, then its frames, innermost first.
pub(crate) fn parse_javascript(text: &str) -> Parsed {
    let body = text.trim_end_matches('\n');
    // The frames are the run of `at` lines that ends the text, so the message may hold such lines.
    let (mut run_start, mut end) = (body.len(), body.len());
    let mut frames = VecDeque::new();
    for line in body.rsplit('\n') {
        let Some(rest) = line.strip_prefix("    at ") else { break };
        run_start = end - line.len();
        end = run_start.saturating_sub(1);
        if let Some(frame) = javascript_frame(rest) {
            if frames.len() == FRAMES_MAX {
                frames.pop_back();
            }
            frames.push_front(frame);
        }
    }
    parsed(body[..run_start].trim_end_matches('\n'), frames)
}

/// What follows `  File "` in a traceback: the file, then the frame it names. A frame of another file
/// or with no usable line is `Some(None)`; `None` is a line outside the grammar.
fn python_frame(rest: &str, user_lines: u32) -> Option<Option<Frame>> {
    let (file, rest) = rest.split_once("\", line ")?;
    let (line, name) = match rest.split_once(", in ") {
        Some((line, name)) => (line, Some(name)),
        None => (rest, None),
    };
    let line = number(line).filter(|l| file == "verb" && *l <= user_lines);
    Some(line.map(|l| frame(name, l, None)))
}

/// A monty traceback: the header, each frame outermost first with indented source preview lines,
/// then the message. The preview lines are never kept. `user_lines` is the length of the verb's own
/// source: frames past it are the runner's.
pub(crate) fn parse_python(text: &str, user_lines: u32) -> Parsed {
    let Some(traceback) = text.strip_prefix("Traceback (most recent call last):\n") else {
        return parsed(text, VecDeque::new());
    };
    let mut frames = VecDeque::new();
    let mut in_frame = false;
    let mut offset = 0;
    for line in traceback.split('\n') {
        if offset > TRACEBACK_WALK_BYTES {
            break;
        }
        if let Some(rest) = line.strip_prefix("  File \"") {
            let Some(found) = python_frame(rest, user_lines) else { break };
            in_frame = true;
            if let Some(found) = found {
                if frames.len() == FRAMES_MAX {
                    frames.pop_back();
                }
                frames.push_front(found);
            }
        } else if in_frame && (line.starts_with("    ") || line.starts_with("  [Previous line repeated ")) {
            // A source preview, or the note for frames left out.
        } else if line.is_empty() || line.starts_with(' ') {
            break;
        } else {
            return parsed(&traceback[offset..], frames);
        }
        offset += line.len() + 1;
    }
    let last = text.trim_end_matches('\n').rsplit('\n').next().unwrap_or_default();
    let readable = !last.is_empty() && !last.starts_with(' ');
    parsed(if readable { last } else { UNREADABLE }, VecDeque::new())
}

/// What a host fault carried as a trap answers. Its text may hold a store's or the engine's words, so only
/// the host's own constant refusal is served as written.
pub(crate) fn host_fault_detail(text: &str) -> &str {
    if crate::wasm_exec::component_charge::is_ceiling_detail(text) {
        text
    } else {
        HOST_FAULT_DETAIL
    }
}

/// `text` as an operator's log line holds it: cut, with control and format characters escaped.
pub(crate) fn log_safe(text: &str) -> String {
    crate::egress::escape_for_audit(&bounded(text, TEXT_MAX_BYTES)).into_owned()
}

/// Logs a host fault's text. The ceiling refusal is left out: it is logged once per component where the
/// component is refused, and would otherwise repeat on every call.
pub(crate) fn log_host_fault(text: &str) {
    if crate::wasm_exec::component_charge::is_ceiling_detail(text) {
        return;
    }
    let text = log_safe(text);
    tracing::error!(target: crate::telemetry::facade::TARGET_GUEST_WASM, "the host could not run a verb: {text}");
}

/// The most text one failure puts in a worker's reply, before JSON escapes.
pub(crate) const WIRE_FAILURE_MAX_BYTES: usize =
    2 * TEXT_MAX_BYTES + FRAMES_MAX * NAME_MAX_BYTES + ROUTE_MAX_BYTES + CODE_SHA_MAX_BYTES + OWNER_MAX_BYTES;

/// The `detail` of a worker's error. For a verb that failed to run it is this process's own
/// sentence, whatever the worker wrote (ADR-0214).
pub(crate) fn worker_detail(code: &str, detail: String, ceiling: u64) -> String {
    use crate::wasm_exec::component_charge::{ceiling_detail, is_ceiling_detail};
    match FailureKind::of_code(code) {
        None => detail,
        Some(FailureKind::Trap) if detail == HOST_FAULT_DETAIL => detail,
        // The number in the ceiling refusal is the parent's, whatever the worker wrote (ADR-0168 D8).
        Some(FailureKind::Trap) if is_ceiling_detail(&detail) => ceiling_detail(ceiling),
        Some(kind) => kind.detail().to_string(),
    }
}

/// `text` cut to `max` bytes on a character boundary, with U+0000 replaced.
fn bounded(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max));
    for c in text.chars() {
        let c = if c == '\0' { '\u{fffd}' } else { c };
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    out
}

/// A failed frame as it crosses from a worker.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct WireFailure {
    /// The code of the failure's kind: `trap` or `script-error`.
    pub kind: String,
    pub message: String,
    pub position: Option<(u32, Option<u32>)>,
    /// `(name, line, column)`, innermost first.
    pub frames: Vec<(Option<String>, u32, Option<u32>)>,
    pub route: String,
    pub code_sha: String,
    pub lent: bool,
    /// The failed verb's owner when it failed.
    #[serde(default)]
    pub owner: String,
    /// The raw text, for the parent's log only.
    pub log_text: String,
}

/// One failed frame. Everything the runtime said is text the verb's caller may not be allowed to
/// see, so it is private and neither `Debug` nor `Display` prints it.
#[derive(Clone)]
pub struct Failure {
    kind: FailureKind,
    message: String,
    position: Option<(u32, Option<u32>)>,
    frames: Vec<Frame>,
    /// The failed frame's deployed route, such as `pantry/{id}:recount`; empty until it is placed.
    route: String,
    code_sha: String,
    lent: bool,
    /// The verb's owner when it failed: lent text stays with them after a reown.
    owner: String,
    /// The raw text, for the operator's log only.
    log_text: String,
    /// The code and detail callers see instead of the kind's, once a site check refused the error (ADR-0221 D7).
    outward: Option<(&'static str, &'static str)>,
}

impl Failure {
    /// A wasm trap, or any other error that ended the guest's run.
    pub(crate) fn trap(text: &str) -> Self {
        Self::new(FailureKind::Trap, Parsed { message: bounded(text, TEXT_MAX_BYTES), ..Parsed::default() }, text)
    }

    /// A script's uncaught error.
    pub(crate) fn script_error(text: &str, language: Language) -> Self {
        let parsed = match language {
            Language::JavaScript => parse_javascript(text),
            Language::Python { user_lines } => parse_python(text, user_lines),
        };
        Self::new(FailureKind::ScriptError, parsed, text)
    }

    fn new(kind: FailureKind, parsed: Parsed, text: &str) -> Self {
        Self {
            kind,
            message: parsed.message,
            position: parsed.position,
            frames: parsed.frames,
            route: String::new(),
            code_sha: String::new(),
            lent: false,
            owner: String::new(),
            log_text: bounded(text, TEXT_MAX_BYTES),
            outward: None,
        }
    }

    /// Records the frame that failed: its route, the hash of its code, its owner and whether it ran on lent
    /// authority.
    pub(crate) fn place(&mut self, route: &str, code_sha: &str, owner: &str, lent: bool) {
        if self.route.is_empty() {
            self.route = route.trim_start_matches('/').to_string();
            self.code_sha = code_sha.to_string();
            // Dropped when a worker's reply would drop it, so both backends withhold the same.
            self.owner = if owner.len() > OWNER_MAX_BYTES { String::new() } else { owner.to_string() };
            self.lent = lent;
        }
    }

    /// The failure as a worker puts it in its reply.
    pub(crate) fn to_wire(&self) -> WireFailure {
        WireFailure {
            kind: self.kind.code().to_string(),
            message: self.message.clone(),
            position: self.position,
            frames: self.frames.iter().map(|f| (f.name.clone(), f.line, f.column)).collect(),
            route: self.route.clone(),
            code_sha: self.code_sha.clone(),
            lent: self.lent,
            owner: self.owner.clone(),
            log_text: self.log_text.clone(),
        }
    }

    /// A worker's failure with every bound applied again: the worker may be compromised. `None` when
    /// its kind is not the reply's `code`.
    pub(crate) fn from_wire(wire: WireFailure, code: &str) -> Option<Self> {
        let kind = FailureKind::of_code(&wire.kind).filter(|kind| kind.code() == code)?;
        let whole = |text: String, max: usize| {
            if text.len() <= max && !text.contains('\0') {
                text
            } else {
                String::new()
            }
        };
        let column = |column: Option<u32>| column.filter(|c| *c > 0);
        Some(Self {
            kind,
            message: bounded(&wire.message, TEXT_MAX_BYTES),
            position: wire.position.filter(|(line, _)| *line > 0).map(|(line, c)| (line, column(c))),
            frames: wire
                .frames
                .iter()
                .filter(|(_, line, _)| *line > 0)
                .take(FRAMES_MAX)
                .map(|(name, line, c)| frame(name.as_deref(), *line, column(*c)))
                .collect(),
            route: whole(wire.route, ROUTE_MAX_BYTES),
            code_sha: whole(wire.code_sha, CODE_SHA_MAX_BYTES),
            lent: wire.lent,
            owner: whole(wire.owner, OWNER_MAX_BYTES),
            log_text: bounded(&wire.log_text, TEXT_MAX_BYTES),
            outward: None,
        })
    }

    /// The failure as an operation keeps it: bounded again, and without the log text.
    #[cfg(feature = "postgres")]
    pub(crate) fn to_record(&self) -> Option<serde_json::Value> {
        let mut wire = self.to_wire();
        wire.log_text = String::new();
        let kept = Self::from_wire(wire, self.kind.code())?.to_wire();
        serde_json::to_value(kept).ok()
    }

    /// A stored failure; `None` for anything [`Self::to_record`] did not write.
    #[cfg(feature = "postgres")]
    pub(crate) fn from_record(record: serde_json::Value) -> Option<Self> {
        let wire: WireFailure = serde_json::from_value(record).ok()?;
        let code = FailureKind::of_code(&wire.kind)?.code();
        Self::from_wire(wire, code)
    }

    pub(crate) fn code(&self) -> &'static str {
        self.outward.map_or_else(|| self.kind.code(), |(code, _)| code)
    }

    pub(crate) fn detail(&self) -> &'static str {
        self.outward.map_or_else(|| self.kind.detail(), |(_, detail)| detail)
    }

    /// Answer callers with `code` and `detail`; the failure and its `restact_failure` member stay.
    pub(crate) fn answer_as(&mut self, code: &'static str, detail: &'static str) {
        self.outward = Some((code, detail));
    }

    /// The runtime's own words, for the operator's log only.
    pub(crate) fn log_text(&self) -> &str {
        &self.log_text
    }

    /// The failed frame's route, code hash and whether it ran on lent authority: what decides who reads
    /// [`Self::member`].
    pub(crate) fn placed(&self) -> (&str, &str, bool) {
        (&self.route, &self.code_sha, self.lent)
    }

    /// The failed verb's owner at the time of the failure.
    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }

    /// The failure without the log text, which no stored record holds.
    pub(crate) fn without_log_text(mut self) -> Self {
        self.log_text = String::new();
        self
    }

    /// The problem's `restact_failure` member (the draft's "Failure detail"), or `None` when the runtime gave
    /// no message. For a caller who passed the authority test on [`Self::placed`] only.
    pub(crate) fn member(&self) -> Option<serde_json::Value> {
        if self.message.is_empty() {
            return None;
        }
        let source = serde_json::json!({ "name": self.route });
        let at = |line: u32, column: Option<u32>| {
            let mut at = serde_json::Map::from_iter([("source".into(), source.clone()), ("line".into(), line.into())]);
            if let Some(column) = column {
                at.insert("column".into(), column.into());
            }
            at
        };
        let mut member = self.position.map(|(line, column)| at(line, column)).unwrap_or_default();
        member.insert("message".into(), self.message.clone().into());
        if !self.frames.is_empty() {
            let frames = self.frames.iter().map(|f| {
                let mut frame = at(f.line, f.column);
                if let Some(name) = &f.name {
                    frame.insert("name".into(), name.clone().into());
                }
                serde_json::Value::Object(frame)
            });
            member.insert("stackFrames".into(), frames.collect());
        }
        Some(member.into())
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.detail())
    }
}

impl std::fmt::Debug for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Failure").field("code", &self.code()).field("detail", &self.detail()).finish_non_exhaustive()
    }
}

/// The last failure of each kind among the direct children of one frame, so a verb that passes a
/// child's error on unchanged passes on the failure itself.
#[derive(Default)]
pub(crate) struct ChildFailures {
    trap: Option<Box<Failure>>,
    script: Option<Box<Failure>>,
    limit: Option<CallLimit>,
}

impl ChildFailures {
    /// A limit this frame set for a call ended it, and the frame was answered `call-limit`.
    pub(crate) fn met_limit(&mut self, limit: CallLimit) {
        self.limit = Some(limit);
    }

    /// The limit this frame was last told of, if any.
    pub(crate) fn limit(&self) -> Option<CallLimit> {
        self.limit
    }

    pub(crate) fn keep(&mut self, failure: Box<Failure>) {
        match failure.kind {
            FailureKind::Trap => self.trap = Some(failure),
            FailureKind::ScriptError => self.script = Some(failure),
        }
    }

    /// The child's failure, when `code` and `message` are exactly what the host gave this frame for it.
    pub(crate) fn passed_on(&mut self, code: &str, message: &str) -> Option<Box<Failure>> {
        [&mut self.trap, &mut self.script]
            .into_iter()
            .find(|kept| kept.as_ref().is_some_and(|f| f.code() == code && f.detail() == message))?
            .take()
    }
}

#[cfg(test)]
impl Failure {
    /// Every field, for tests of what crosses a boundary.
    pub(crate) fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "kind": self.code(),
            "message": self.message,
            "position": self.position,
            "frames": self.frames.iter().map(|f| serde_json::json!([f.name, f.line, f.column])).collect::<Vec<_>>(),
            "route": self.route,
            "code_sha": self.code_sha,
            "lent": self.lent,
            "log_text": self.log_text,
        })
    }
}

/// The error a failed frame ends in, for tests that only look at how it prints.
#[cfg(test)]
pub(crate) fn runtime_failure(trapped: bool, message: &str) -> crate::wasm_exec::InvokeError {
    let failure = if trapped { Failure::trap(message) } else { Failure::script_error(message, Language::JavaScript) };
    crate::wasm_exec::InvokeError::VerbFailed(Box::new(failure))
}
