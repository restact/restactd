//! The root HTTP frame carrier (ADR-0161 D8, D9): the request one frame sees, the sticky first
//! refusal and its precedence against a trap or limit, and the one content-type channel.
//!
//! The entry is explicit: the root frame reads the request the caller passed to `invoke_http`,
//! never the thread-local, which stays only the tree-wide collector. Every other frame, a
//! lifecycle hook fired inside the call included, sees the synthetic request of its kind.
//!
//! The same state holds what the frame's `response` setters stored. Each setter is checked at the
//! call through the pure rules of `response.rs` (D11) and the whole response again when the root
//! returns; the first refusal is sticky (D9).

use super::webhook::account::CostAccount;
use super::response::{self, AssembledResponse, RedirectGrant, ResponseRules};
use crate::request::RequestContext;
use crate::wasm_exec::{InvokeError, VerbKind};

/// What the edge hands `invoke_http`: the request's method and the account the quota check and
/// debit use. The header fields a verb sees are only those it declares (ADR-0161 D12); the edge
/// builds the entry from the raw header map (D8).
#[derive(Clone, Debug)]
pub(crate) struct HttpEntry {
    method: String,
    cost_account: Option<CostAccount>,
    accessor: bool,
}

impl HttpEntry {
    pub(crate) fn new(method: &str) -> Self {
        Self { method: method.to_string(), cost_account: None, accessor: false }
    }

    /// An accessor a data-plane request dispatched to: the request's own method, the root for the
    /// response, and no route request, so it sees the synthetic request (ADR-0161 D8, D15).
    pub(crate) fn accessor(method: &str) -> Self {
        Self { accessor: true, ..Self::new(method) }
    }

    /// The entry a worker rebuilds from the wire's kind.
    pub(crate) fn from_wire(method: &str, kind: &str) -> Self {
        if kind == "accessor" { Self::accessor(method) } else { Self::new(method) }
    }

    pub(crate) fn is_accessor(&self) -> bool {
        self.accessor
    }

    pub(crate) fn wire_kind(&self) -> &'static str {
        if self.accessor { "accessor" } else { "http" }
    }

    /// The request context the run's tree-wide collector holds: a route entry keeps the request's
    /// header fields, an accessor entry none.
    pub(crate) fn request_context(&self, headers: Vec<(String, String)>) -> RequestContext {
        RequestContext::new(&self.method, if self.accessor { Vec::new() } else { headers })
    }

    /// Bill `account` instead of the caller's own label.
    pub(crate) fn with_account(mut self, account: CostAccount) -> Self {
        self.cost_account = Some(account);
        self
    }

    pub(crate) fn method(&self) -> &str {
        &self.method
    }

    /// The entry's account, if the edge set one.
    pub(crate) fn account(&self) -> Option<&CostAccount> {
        self.cost_account.as_ref()
    }

    /// The account the tree pays: the entry's, else the caller's own label.
    pub(crate) fn cost_account(&self, caller_label: &str) -> CostAccount {
        self.cost_account.clone().unwrap_or_else(|| CostAccount::principal(caller_label))
    }
}

/// What `invoke_http` answers: the status, header fields and content type the edge writes, and the body.
#[derive(Clone, Debug)]
pub(crate) struct HttpOutcome {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

/// What a deployed HTTP verb's record fixes for its responses: kind, accessor, redirect grant,
/// the operator's listed origins and the content types it may set.
#[derive(Clone, Debug)]
pub(crate) struct FrameRules {
    pub kind: VerbKind,
    /// The verb's own name, which the status table keys an accessor's answers on.
    pub verb_name: Option<String>,
    pub grant: RedirectGrant,
    pub listed_origins: Vec<String>,
    pub declared_types: Vec<String>,
}

impl FrameRules {
    fn as_rules<'a>(&'a self, listed: &'a [&'a str], declared: &'a [&'a str]) -> ResponseRules<'a> {
        ResponseRules { kind: self.kind, accessor: self.verb_name.as_deref(), grant: self.grant, listed_origins: listed, declared_types: declared }
    }
}

/// How the verb's own language spells the calls the frame refuses, so a detail names the call the
/// author wrote (ADR-0161 D6).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Spelling {
    Component,
    JavaScript,
    Python,
}

/// The calls whose refusal details name the caller's spelling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum HttpCall {
    SetStatus,
    SetHeader,
    SetContentType,
    RequestHeader,
}

impl Spelling {
    pub(crate) fn call(self, call: HttpCall) -> &'static str {
        use HttpCall::*;
        match (self, call) {
            (Self::Component, SetStatus) => "response.set-status",
            (Self::Component, SetHeader) => "response.set-header",
            (Self::Component, SetContentType) => "response.set-content-type",
            (Self::JavaScript, SetStatus) => "response.setStatus",
            (Self::JavaScript, SetHeader) => "response.setHeader",
            (Self::JavaScript, SetContentType) => "response.setContentType",
            (Self::Python, SetStatus) => "response.set_status",
            (Self::Python, SetHeader) => "response.set_header",
            (Self::Python, SetContentType) => "response.set_content_type",
            (_, RequestHeader) => "request.header",
        }
    }
}

/// An `event.publish` an HTTP frame holds until its commit (ADR-0161 D10).
#[derive(Debug)]
pub(crate) struct BufferedEvent {
    pub topic: String,
    pub name: String,
    pub data: String,
}

/// The marks an HTTP frame takes when it starts, so a late publish is judged against the moment the
/// frame began (ADR-0161 D10, ADR-0158 D7): the deletion mark and the reserved dispatch value `S0`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameMarks {
    pub deletion: u64,
    pub s0: u64,
}

/// One frame's HTTP state, carried on its `HostState`.
#[derive(Debug)]
pub(crate) struct HttpFrame {
    spelling: Spelling,
    root: bool,
    method: String,
    headers: Vec<(String, String)>,
    refusal: Option<String>,
    content_type: Option<String>,
    /// `None` for a verb deployed without `http=true`: its setters are refused.
    rules: Option<FrameRules>,
    status: Option<u16>,
    /// The fields the verb set, by lowercased name, in the order first set.
    response_headers: Vec<(String, String)>,
    /// The fields to send, as the assembled check stored them.
    sent_headers: Vec<(String, String)>,
    /// The events the verb published, in call order, held until the commit.
    events: Vec<BufferedEvent>,
    /// Taken at frame start for a frame that may publish; `None` for one that cannot.
    marks: Option<FrameMarks>,
}

impl HttpFrame {
    /// The root frame: the entry's request.
    pub(crate) fn root(entry: &HttpEntry) -> Self {
        Self { root: true, method: entry.method.clone(), ..Self::blank() }
    }

    /// Any other frame: the kind's method.
    pub(crate) fn synthetic(kind: VerbKind) -> Self {
        Self { root: false, method: kind.method().to_string(), ..Self::blank() }
    }

    fn blank() -> Self {
        Self {
            spelling: Spelling::Component,
            root: false,
            method: String::new(),
            headers: Vec::new(),
            refusal: None,
            content_type: None,
            rules: None,
            status: None,
            response_headers: Vec::new(),
            sent_headers: Vec::new(),
            events: Vec::new(),
            marks: None,
        }
    }

    /// The deployed record's response rules; absent for a verb that is not an HTTP verb.
    pub(crate) fn with_rules(mut self, rules: Option<FrameRules>) -> Self {
        self.rules = rules;
        self
    }

    pub(crate) fn with_spelling(mut self, spelling: Spelling) -> Self {
        self.spelling = spelling;
        self
    }

    pub(crate) fn spelling(&self) -> Spelling {
        self.spelling
    }

    /// Whether this frame belongs to a verb deployed with `http=true` (ADR-0161 D9).
    pub(crate) fn is_http(&self) -> bool {
        self.rules.is_some()
    }

    /// A status of 400 or more is an error return for the commit: nothing persists and the buffered
    /// events are dropped, while the body is still served (ADR-0161 D9).
    pub(crate) fn discards_commit(&self) -> bool {
        self.is_http() && self.status.is_some_and(|s| s >= 400)
    }

    /// The failure a frame that is not the entry's root answers with a status of 400 or more: the
    /// draft's composition table maps the status to a code, and the header fields and content type
    /// are dropped (ADR-0161 D15). The root keeps its status for the edge.
    pub(crate) fn failed_outcome(&self) -> Option<InvokeError> {
        let status = self.status.filter(|s| *s >= 400 && self.is_http() && !self.root)?;
        let code = match status {
            403 => "forbidden",
            404 | 410 => "not-found",
            409 => "conflict",
            _ => "invalid-input",
        };
        Some(InvokeError::Guest { code: code.to_string(), message: format!("the verb answered {status}") })
    }

    pub(crate) fn set_marks(&mut self, marks: FrameMarks) {
        self.marks = Some(marks);
    }

    pub(crate) fn marks(&self) -> Option<FrameMarks> {
        self.marks
    }

    /// Hold an event the call checked, to publish after the commit (ADR-0161 D10).
    pub(crate) fn buffer_event(&mut self, topic: String, name: String, data: String) {
        self.events.push(BufferedEvent { topic, name, data });
    }

    pub(crate) fn take_events(&mut self) -> Vec<BufferedEvent> {
        std::mem::take(&mut self.events)
    }

    pub(crate) fn method(&self) -> &str {
        &self.method
    }

    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers.iter().find(|(k, _)| *k == name).map(|(_, v)| v.as_str())
    }

    /// Keep the first refusal; a later one never replaces it.
    pub(crate) fn refuse(&mut self, detail: &str) {
        self.refusal.get_or_insert_with(|| detail.to_string());
    }

    pub(crate) fn refusal(&self) -> Option<&str> {
        self.refusal.as_deref()
    }

    /// The frame's result with the refusal applied: a success or the guest's own error becomes
    /// `invalid-verb-response`; a trap or a limit outcome keeps precedence (D9).
    pub(crate) fn settle(&self, r: Result<Vec<u8>, InvokeError>) -> Result<Vec<u8>, InvokeError> {
        match (r, self.refusal.as_ref()) {
            (Ok(_) | Err(InvokeError::Guest { .. }), Some(detail)) => {
                Err(InvokeError::Refused { code: "invalid-verb-response".to_string(), detail: detail.clone() })
            }
            (r, _) => r,
        }
    }

    /// `response.setStatus`: check at the call, store, or refuse (sticky). Returns the detail on refusal.
    pub(crate) fn call_set_status(&mut self, status: u16) -> Result<(), String> {
        let call = self.spelling.call(HttpCall::SetStatus);
        let Some(r) = self.rules.as_ref() else { return Err(self.reject_plain(call)) };
        match response::check_status(r.kind, r.verb_name.as_deref(), r.grant, status) {
            Ok(()) => {
                self.status = Some(status);
                Ok(())
            }
            Err(e) => Err(self.reject(&format!("{call}({status}): {}", e.detail))),
        }
    }

    /// `response.setHeader`: the field is checked at the call and replaces an earlier one by name.
    pub(crate) fn call_set_header(&mut self, name: &str, value: &str) -> Result<(), String> {
        let call = self.spelling.call(HttpCall::SetHeader);
        let Some(r) = self.rules.as_ref() else { return Err(self.reject_plain(call)) };
        let (listed, declared) = (strs(&r.listed_origins), strs(&r.declared_types));
        match response::validate_header(&r.as_rules(&listed, &declared), name, value) {
            Ok(_) => {
                let lower = name.to_ascii_lowercase();
                match self.response_headers.iter_mut().find(|(n, _)| *n == lower) {
                    Some(slot) => slot.1 = value.to_string(),
                    None => self.response_headers.push((lower, value.to_string())),
                }
                Ok(())
            }
            Err(e) => {
                Err(self.reject(&format!("{call}('{}'): {}", response::printable(name), e.detail)))
            }
        }
    }

    /// `response.setContentType`: must be one the verb declares.
    pub(crate) fn call_set_content_type(&mut self, value: &str) -> Result<(), String> {
        let call = self.spelling.call(HttpCall::SetContentType);
        let Some(r) = self.rules.as_ref() else { return Err(self.reject_plain(call)) };
        let declared = strs(&r.declared_types);
        match response::check_content_type(value, &declared) {
            Ok(()) => {
                self.content_type = Some(value.to_string());
                Ok(())
            }
            Err(e) => Err(self.reject(&format!("{call}: {}", e.detail))),
        }
    }

    fn reject_plain(&mut self, call: &str) -> String {
        self.reject(&format!("{call} is available only to a verb deployed with http=true"))
    }

    /// Record the refusal (the first one stays) and return the detail for the guest.
    fn reject(&mut self, detail: &str) -> String {
        self.refuse(detail);
        detail.to_string()
    }

    /// The root's whole response, checked as the frame returns with `body_len` bytes of payload.
    /// A refusal is recorded; otherwise the stored fields are kept for the outcome.
    pub(crate) fn assemble(&mut self, body_len: usize) {
        let (true, None, Some(r)) = (self.root, &self.refusal, &self.rules) else { return };
        let (listed, declared) = (strs(&r.listed_origins), strs(&r.declared_types));
        let resp = AssembledResponse {
            status: self.status.unwrap_or(200),
            headers: &self.response_headers,
            content_type: self.content_type.as_deref(),
            body_len,
        };
        match response::check_response(&r.as_rules(&listed, &declared), &resp) {
            Ok(sent) => self.sent_headers = sent,
            Err(e) => self.refuse(&e.detail),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_content_type(&mut self, value: &str) {
        self.content_type = Some(value.to_string());
    }

    /// When the root frame returns successfully, hand its response to the one channel the edge
    /// reads (D8). A failed frame never calls this, so it leaves the channel empty.
    pub(crate) fn finish_root(&self, ctx: &RequestContext) {
        if !self.root {
            return;
        }
        if let Some(ct) = &self.content_type {
            ctx.set_content_type(ct.clone());
        }
        ctx.set_http_response(self.status.unwrap_or(200), self.sent_headers.clone());
    }
}

fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}
