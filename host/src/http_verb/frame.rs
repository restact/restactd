//! The root HTTP frame carrier (ADR-0161 D8, D9): the request one frame sees, the sticky first
//! refusal and its precedence against a trap or limit, and the one content-type channel.
//!
//! The entry is explicit: the root frame reads the request the caller passed to `invoke_http`,
//! never the thread-local, which stays only the tree-wide collector. Every other frame, a
//! lifecycle hook fired inside the call included, sees the synthetic request of its kind.

use crate::request::RequestContext;
use crate::wasm_exec::{InvokeError, VerbKind};

/// What the edge hands `invoke_http`: the request's method and the account the quota check and
/// debit use. The header fields a verb sees are only those it declares (ADR-0161 D6), so none here.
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

/// One frame's HTTP state, carried on its `HostState`.
#[derive(Debug)]
pub(crate) struct HttpFrame {
    root: bool,
    method: String,
    headers: Vec<(String, String)>,
    refusal: Option<String>,
    content_type: Option<String>,
}

impl HttpFrame {
    /// The root frame: the entry's request.
    pub(crate) fn root(entry: &HttpEntry) -> Self {
        Self { root: true, method: entry.method.clone(), headers: Vec::new(), refusal: None, content_type: None }
    }

    /// Any other frame: the kind's method, or the accessor's data-plane method when one is passed.
    pub(crate) fn synthetic(kind: VerbKind, accessor_method: Option<&str>) -> Self {
        Self {
            root: false,
            method: accessor_method.unwrap_or_else(|| kind.method()).to_string(),
            headers: Vec::new(),
            refusal: None,
            content_type: None,
        }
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

    pub(crate) fn set_content_type(&mut self, value: &str) {
        self.content_type = Some(value.to_string());
    }

    /// When the root frame returns, hand its content type to the one channel the edge reads (D8).
    pub(crate) fn finish_root(&self, ctx: &RequestContext) {
        if let (true, Some(ct)) = (self.root, &self.content_type) {
            ctx.set_content_type(ct.clone());
        }
    }
}
