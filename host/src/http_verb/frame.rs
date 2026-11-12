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

use super::response::{self, AssembledResponse, RedirectGrant, ResponseRules};
use crate::request::RequestContext;
use crate::wasm_exec::{InvokeError, VerbKind};

/// What the edge hands `invoke_http`: the request's method and the account the quota check and
/// debit use. The header fields a verb sees are only those it declares (ADR-0161 D12); the edge
/// builds the entry from the raw header map (D8).
#[derive(Clone, Debug)]
pub(crate) struct HttpEntry {
    method: String,
    cost_account: Option<String>,
}

impl HttpEntry {
    pub(crate) fn new(method: &str) -> Self {
        Self { method: method.to_string(), cost_account: None }
    }

    /// Bill `account` instead of the caller's own label.
    #[cfg(test)]
    pub(crate) fn with_cost_account(mut self, account: &str) -> Self {
        self.cost_account = Some(account.to_string());
        self
    }

    pub(crate) fn method(&self) -> &str {
        &self.method
    }

    /// The quota key: the entry's account, else the caller's label.
    pub(crate) fn cost_account<'a>(&'a self, caller_label: &'a str) -> &'a str {
        self.cost_account.as_deref().unwrap_or(caller_label)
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
    pub accessor: Option<String>,
    pub grant: RedirectGrant,
    pub listed_origins: Vec<String>,
    pub declared_types: Vec<String>,
}

impl FrameRules {
    fn as_rules<'a>(&'a self, listed: &'a [&'a str], declared: &'a [&'a str]) -> ResponseRules<'a> {
        ResponseRules { kind: self.kind, accessor: self.accessor.as_deref(), grant: self.grant, listed_origins: listed, declared_types: declared }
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
}

impl HttpFrame {
    /// The root frame: the entry's request.
    pub(crate) fn root(entry: &HttpEntry) -> Self {
        Self { root: true, method: entry.method.clone(), ..Self::blank() }
    }

    /// Any other frame: the kind's method, or the accessor's data-plane method when one is passed.
    pub(crate) fn synthetic(kind: VerbKind, accessor_method: Option<&str>) -> Self {
        Self {
            root: false,
            method: accessor_method.unwrap_or_else(|| kind.method()).to_string(),
            ..Self::blank()
        }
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
        match response::check_status(r.kind, r.accessor.as_deref(), r.grant, status) {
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
