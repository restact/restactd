//! What a failed verb's runtime said, and the fixed words every caller gets instead (ADR-0214).

/// The `detail` of each way a verb can fail outside its own error. They name nothing about the verb.
pub(crate) const TRAP_DETAIL: &str = "a verb stopped with a trap";
pub(crate) const SCRIPT_ERROR_DETAIL: &str = "a script raised an error that it did not handle";
/// A fault of the host's that shares the `trap` code: nothing the verb did.
pub(crate) const HOST_FAULT_DETAIL: &str = "the host could not run the verb";

/// The most of a runtime's text that is kept, in bytes.
const TEXT_MAX_BYTES: usize = 4096;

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

/// One stack frame; lines and columns count from 1.
#[derive(Debug, Default)]
#[allow(dead_code)]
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

#[allow(dead_code)]
pub(crate) fn parse_javascript(_text: &str) -> Parsed {
    Parsed::default()
}

/// `user_lines` is the length of the verb's own source: frames past it are the runner's.
#[allow(dead_code)]
pub(crate) fn parse_python(_text: &str, _user_lines: u32) -> Parsed {
    Parsed::default()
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

/// Logs a host fault's text.
pub(crate) fn log_host_fault(text: &str) {
    let text = crate::egress::escape_for_audit(text);
    tracing::error!(target: crate::telemetry::facade::TARGET_GUEST_WASM, "the host could not run a verb: {text}");
}

/// The `detail` of a worker's error. For a verb that failed to run it is this process's own
/// sentence, whatever the worker wrote (ADR-0214).
pub(crate) fn worker_detail(code: &str, detail: String) -> String {
    match FailureKind::of_code(code) {
        None => detail,
        Some(FailureKind::Trap) if host_fault_detail(&detail) == detail => detail,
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

/// One failed frame. Everything the runtime said is text the verb's caller may not be allowed to
/// see, so it is private and neither `Debug` nor `Display` prints it.
// The position, frames and frame identity are read by the member a permitted caller gets.
#[allow(dead_code)]
pub struct Failure {
    kind: FailureKind,
    message: String,
    position: Option<(u32, Option<u32>)>,
    frames: Vec<Frame>,
    /// The failed frame's deployed route, such as `pantry/{id}:recount`; empty until it is placed.
    route: String,
    code_sha: String,
    lent: bool,
    /// The raw text, for the operator's log only.
    log_text: String,
}

impl Failure {
    /// A wasm trap, or any other error that ended the guest's run.
    pub(crate) fn trap(text: &str) -> Self {
        Self::new(FailureKind::Trap, Parsed { message: bounded(text, TEXT_MAX_BYTES), ..Parsed::default() }, text)
    }

    /// A script's uncaught error.
    pub(crate) fn script_error(text: &str) -> Self {
        Self::new(
            FailureKind::ScriptError,
            Parsed { message: bounded(text, TEXT_MAX_BYTES), ..Parsed::default() },
            text,
        )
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
            log_text: bounded(text, TEXT_MAX_BYTES),
        }
    }

    /// Records the frame that failed: its route, the hash of its code and whether it ran on lent authority.
    pub(crate) fn place(&mut self, route: &str, code_sha: &str, lent: bool) {
        if self.route.is_empty() {
            self.route = route.trim_start_matches('/').to_string();
            self.code_sha = code_sha.to_string();
            self.lent = lent;
        }
    }

    #[cfg(test)]
    pub(crate) fn kind(&self) -> FailureKind {
        self.kind
    }

    pub(crate) fn code(&self) -> &'static str {
        self.kind.code()
    }

    pub(crate) fn detail(&self) -> &'static str {
        self.kind.detail()
    }

    /// The runtime's own words, for the operator's log only.
    pub(crate) fn log_text(&self) -> &str {
        &self.log_text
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
}

impl ChildFailures {
    pub(crate) fn keep(&mut self, failure: Box<Failure>) {
        match failure.kind {
            FailureKind::Trap => self.trap = Some(failure),
            FailureKind::ScriptError => self.script = Some(failure),
        }
    }

    /// The child's failure, when `code` and `message` are exactly what the host gave this frame for it.
    pub(crate) fn passed_on(&mut self, code: &str, message: &str) -> Option<Box<Failure>> {
        let kind = FailureKind::of_code(code)?;
        if message != kind.detail() {
            return None;
        }
        match kind {
            FailureKind::Trap => self.trap.take(),
            FailureKind::ScriptError => self.script.take(),
        }
    }
}

/// The error a failed frame ends in, for tests that only look at how it prints.
#[cfg(test)]
pub(crate) fn runtime_failure(trapped: bool, message: &str) -> crate::wasm_exec::InvokeError {
    let failure = if trapped { Failure::trap(message) } else { Failure::script_error(message) };
    crate::wasm_exec::InvokeError::VerbFailed(Box::new(failure))
}
