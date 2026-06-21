//! Per-request representation-negotiation context (ADR-0052 Phase 4).
//!
//! Carries the request's `Accept` + method — the read-only inputs a native verb
//! negotiates a representation on — plus a one-shot channel for a per-invocation
//! response `Content-Type` the verb may set (overriding the deploy-time `produces`).
//!
//! It is exposed to the ROOT invocation frame via a thread-local (the invoke tree runs
//! synchronously on one blocking-pool thread; composed sub-frames do not negotiate, so
//! they see `None`). Set with [`with_request`], which clears it on return — safe for
//! the reused blocking pool. NOTE: under `RESTACT_ISOLATION=process` the context does
//! not cross to the worker, so Accept-negotiation by a native verb is in-process for
//! now (documented; the request would ride the worker IPC to extend it).

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use crate::sync::LockExt;

/// The request's negotiation inputs + the verb's response-Content-Type channel.
pub struct RequestContext {
    /// The request method (`GET`, `POST`, …).
    pub method: String,
    /// Request headers (names lowercased). A NATIVE verb is trusted host code, so it
    /// may read any of them — e.g. the federation inbox reading `Signature`/`Digest`/
    /// `Date` to verify an HTTP Signature. (An *uploaded* verb's request-context WIT
    /// capability would filter these; native verbs do not need that.)
    headers: Vec<(String, String)>,
    response_content_type: Mutex<Option<String>>,
}

impl RequestContext {
    pub fn new(method: impl Into<String>, headers: Vec<(String, String)>) -> Self {
        Self {
            method: method.into(),
            headers,
            response_content_type: Mutex::new(None),
        }
    }

    /// A request header value by name (case-insensitive), if present.
    pub fn header(&self, name: &str) -> Option<&str> {
        let lname = name.to_ascii_lowercase();
        self.headers.iter().find(|(k, _)| *k == lname).map(|(_, v)| v.as_str())
    }

    /// The `Accept` header value, if any.
    pub fn accept(&self) -> Option<&str> {
        self.header("accept")
    }

    /// Set the response `Content-Type` for THIS invocation (a native verb negotiating
    /// on `accept`). The HTTP layer reads it after the invocation, overriding the
    /// deploy-time `produces`.
    pub fn set_content_type(&self, ct: impl Into<String>) {
        *self.response_content_type.lock_safe() = Some(ct.into());
    }

    /// The Content-Type a verb chose this invocation, if any.
    pub fn response_content_type(&self) -> Option<String> {
        self.response_content_type.lock_safe().clone()
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<RequestContext>>> = const { RefCell::new(None) };
}

/// Clears the thread-local on drop, so a panic or early return can't leak the context
/// onto the next request that reuses this blocking-pool thread.
struct ClearGuard;
impl Drop for ClearGuard {
    fn drop(&mut self) {
        CURRENT.with(|c| *c.borrow_mut() = None);
    }
}

/// Run `f` with `ctx` as the current request context (visible to the root invocation
/// frame on this thread); the context is cleared when `f` returns.
pub fn with_request<R>(ctx: Arc<RequestContext>, f: impl FnOnce() -> R) -> R {
    CURRENT.with(|c| *c.borrow_mut() = Some(ctx));
    let _guard = ClearGuard;
    f()
}

/// The current request context, if running within [`with_request`] (the root frame).
pub fn current() -> Option<Arc<RequestContext>> {
    CURRENT.with(|c| c.borrow().clone())
}
