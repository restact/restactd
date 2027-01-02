//! Per-request representation-negotiation context (ADR-0053) and the
//! ADR-0083 half-1 read-set collector.
//!
//! Carries the request's `Accept` + method — the read-only inputs a native verb
//! negotiates a representation on — plus a one-shot channel for a per-invocation
//! response `Content-Type` the verb may set (overriding the deploy-time `produces`),
//! plus (ADR-0083) a collector of every object path the invocation's call tree read
//! through the `object` capability, for the `Restact-Read-Set`/`-Coarse` response
//! headers.
//!
//! The `RequestContext` VALUE is exposed to the ROOT invocation frame's `HostState`
//! field (Accept-negotiation is root-only: a composed sub-verb does not negotiate a
//! representation). The thread-local ACCESSOR ([`current`]) is not so limited: the
//! invoke tree runs synchronously on one blocking-pool thread for its whole
//! duration, so [`current`] resolves to the same context from ANY frame — root or
//! composed — for as long as [`with_request`]'s closure is still running. The
//! read-set collector relies on exactly this: a composed sub-verb's own object reads
//! record onto the SAME context the root frame will read back after the tree
//! returns. Set with [`with_request`], which clears the thread-local on return —
//! safe for the reused blocking pool. NOTE: under `RESTACT_ISOLATION=process` the
//! context does not cross to the worker, so Accept-negotiation by a native verb (and
//! ADR-0083 read-set observation) is in-process for now (documented; the request
//! would ride the worker IPC to extend it). The worker returns the definition's
//! `produces` and the tree's fuel measurement for the parent's context.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::auth::Principal;
use crate::policy::{Decision, ReadersResolver};
use crate::sync::LockExt;

/// Safety valve on the read-set collector (ADR-0083): the number of DISTINCT object
/// paths one invocation's call tree may record before [`RequestContext::read_paths`]
/// gives up tracking individual paths and reports `capped = true` instead. Far above
/// the header's own 32-path emission bound (ADR-0083's bounds apply to the FILTERED,
/// about-to-be-emitted set; this bounds the RAW collector so a pathological verb
/// reading many thousands of distinct objects — well past any realistic view's
/// working set — cannot pin unbounded memory on the request). Deliberately NOT the
/// same constant as the emission bound: an ordinary bulk read (a `verb-object-query`
/// page returning a few hundred rows) is expected to sail past 32 and legitimately
/// coarsen to an ancestor path computed over the COMPLETE set; only a collection this
/// much larger indicates the pathological case where the header is dropped instead
/// (see `read_set_headers` in `invoke.rs`).
const MAX_TRACKED_READS: usize = 4096;

/// Safety valve on the `readers:` memo: the distinct (principal, path) answers one request remembers. Past it
/// a new pair is asked every time; stored pairs keep answering.
const MAX_MEMOIZED_READERS: usize = 4096;

/// The `readers:<path>` answers one request has already decided, per principal.
#[derive(Default)]
struct ReadersMemo {
    by_principal: Vec<(Principal, HashMap<String, Decision>)>,
    entries: usize,
}

/// A status and the header fields to send with it.
pub(crate) type HttpResponse = (u16, Vec<(String, String)>);

/// What the HTTP edge knows about a request that the frame which runs it needs too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EdgeMarks {
    /// A `GET` of a bare object path, which an accessor answers: checks of `:get` cover it too (ADR-0221 D3).
    pub bare_read: bool,
    /// An operator's own object write that accessor dispatch hands over without `run-accessor` (ADR-0031).
    pub operator_unchosen: bool,
}

/// The worker knows which definitions actually ran. The HTTP edge checks the credential (ADR-0235).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum FuelAudience {
    OperatorOnly,
    Owner,
    Delegated(std::collections::BTreeMap<String, String>),
}

#[derive(Clone)]
pub(crate) struct MeasuredFuel {
    pub units: u64,
    pub audience: FuelAudience,
}

/// The request's negotiation inputs + the verb's response-Content-Type channel +
/// the ADR-0083 read-set collector.
pub struct RequestContext {
    /// The request method (`GET`, `POST`, …).
    pub method: String,
    /// A `GET` of a bare object path, which an accessor answers: checks of `:get` cover it too (ADR-0221 D3).
    pub(crate) bare_read: bool,
    /// [`EdgeMarks::operator_unchosen`]: the root frame asks on the definition it is about to run.
    pub(crate) operator_unchosen: bool,
    /// Request headers (names lowercased). A NATIVE verb is trusted host code, so it
    /// may read any of them — e.g. the federation inbox reading `Signature`/`Digest`/
    /// `Date` to verify an HTTP Signature. (An *uploaded* verb's request-context WIT
    /// capability would filter these; native verbs do not need that.)
    headers: Vec<(String, String)>,
    /// Set once a verb asked for `Accept`: the response then varies on it.
    accept_read: AtomicBool,
    response_content_type: Mutex<Option<String>>,
    /// The status and header fields an HTTP verb's root frame assembled (ADR-0161 D8).
    http_response: Mutex<Option<HttpResponse>>,
    /// The verb's own text of its `Location`, which the isolation parent resolves again against its own request target.
    location_text: Mutex<Option<String>>,
    /// The `produces` of the definition the request-root invocation RAN: `None` until a root run
    /// records it, then `Some(effective type or None)`. Exactly one root records per request
    /// context (a lifecycle hook runs through `run_tree` and never records); first-record-wins is
    /// only a guard.
    ran_produces: Mutex<Option<Option<String>>>,
    pub(crate) measured_fuel: std::sync::OnceLock<MeasuredFuel>,
    /// ADR-0083 half 1: every DISTINCT object path this invocation's call tree read
    /// through the `object` capability (bound `get`, `get-at`, `get-bytes`(`-at`),
    /// `shape`(`-at`) with each child it lists, and each row a `query`/verb-object-query page returned).
    /// Deliberately UNFILTERED here — the disclosure filter (against the REQUESTING
    /// principal, which may differ from a `runs_as=owner` invocation's actual
    /// runtime principal) is applied once, at emission, over this raw observed set.
    read_paths: Mutex<HashSet<String>>,
    /// Set once [`MAX_TRACKED_READS`] is reached: the true read set is larger than
    /// what was recorded, so neither an exact list nor a safe coarse ancestor can be
    /// computed from it (a partial set could compute an ancestor NARROWER than the
    /// truth — a silent under-invalidation, the exact failure ADR-0083 exists to
    /// avoid). See `read_set_headers`.
    read_paths_capped: Mutex<bool>,
    /// Set once any frame of the request got its input from a site preparation: the read set would then name what
    /// that input chose (ADR-0221 D9).
    prepared_input: AtomicBool,
    /// The operator's listed redirect origins (ADR-0161 D11), which every frame of the tree checks a
    /// `Location` against.
    redirect_origins: Vec<String>,
    /// Set when a worker that may have committed was lost without a decodable reply (ADR-0161 D21).
    unknown_outcome: AtomicBool,
    /// The root frame refused to run because its stored code could not be read: the route and the fault.
    /// Set only by the host's fence check (ADR-0016), never from a guest, so an isolation worker can report it
    /// as a typed field.
    store_fault: Mutex<Option<(String, crate::registry::CodeFault)>>,
    /// The root frame answered with a declared property's refusal, which a keyed call stores as its outcome
    /// (ADR-0020). Set only by the host's frame end.
    property_refused: AtomicBool,
    /// `readers:<path>` answers, keyed by the whole principal asked about and the path (restactd#206).
    /// Lives and dies with this context, so no request sees another's answers.
    readers_memo: Mutex<ReadersMemo>,
}

impl RequestContext {
    pub fn new(method: impl Into<String>, headers: Vec<(String, String)>) -> Self {
        Self {
            method: method.into(),
            bare_read: false,
            operator_unchosen: false,
            headers,
            accept_read: AtomicBool::new(false),
            response_content_type: Mutex::new(None),
            http_response: Mutex::new(None),
            location_text: Mutex::new(None),
            ran_produces: Mutex::new(None),
            measured_fuel: Default::default(),
            read_paths: Mutex::new(HashSet::new()),
            read_paths_capped: Mutex::new(false),
            prepared_input: AtomicBool::new(false),
            redirect_origins: Vec::new(),
            unknown_outcome: AtomicBool::new(false),
            store_fault: Mutex::new(None),
            property_refused: AtomicBool::new(false),
            readers_memo: Mutex::new(ReadersMemo::default()),
        }
    }

    pub(crate) fn mark_prepared_input(&self) {
        self.prepared_input.store(true, Ordering::SeqCst);
    }

    pub(crate) fn took_prepared_input(&self) -> bool {
        self.prepared_input.load(Ordering::SeqCst)
    }

    /// The origins `redirects=listed-origins` may name.
    pub(crate) fn with_redirect_origins(mut self, origins: Vec<String>) -> Self {
        self.redirect_origins = origins;
        self
    }

    pub(crate) fn redirect_origins(&self) -> &[String] {
        &self.redirect_origins
    }

    pub(crate) fn mark_unknown_outcome(&self) {
        self.unknown_outcome.store(true, Ordering::SeqCst);
    }

    pub(crate) fn unknown_outcome(&self) -> bool {
        self.unknown_outcome.load(Ordering::SeqCst)
    }

    pub(crate) fn mark_property_refusal(&self) {
        self.property_refused.store(true, Ordering::SeqCst);
    }

    pub(crate) fn property_refused(&self) -> bool {
        self.property_refused.load(Ordering::SeqCst)
    }

    pub(crate) fn mark_store_fault(&self, route: &str, fault: crate::registry::CodeFault) {
        self.store_fault.lock_safe().get_or_insert_with(|| (route.to_string(), fault));
    }

    pub(crate) fn store_fault(&self) -> Option<(String, crate::registry::CodeFault)> {
        self.store_fault.lock_safe().clone()
    }

    fn readers_memo_get(&self, path: &str, principal: &Principal) -> Option<Decision> {
        let m = self.readers_memo.lock_safe();
        m.by_principal.iter().find(|(p, _)| p == principal)?.1.get(path).copied()
    }

    fn readers_memo_put(&self, path: &str, principal: &Principal, answer: Decision) {
        let mut m = self.readers_memo.lock_safe();
        if m.entries >= MAX_MEMOIZED_READERS {
            return;
        }
        let slot = match m.by_principal.iter().position(|(p, _)| p == principal) {
            Some(i) => i,
            None => {
                m.by_principal.push((principal.clone(), HashMap::new()));
                m.by_principal.len() - 1
            }
        };
        if m.by_principal[slot].1.insert(path.to_string(), answer).is_none() {
            m.entries += 1;
        }
    }

    /// A request header value by name (case-insensitive), if present.
    pub fn header(&self, name: &str) -> Option<&str> {
        let lname = name.to_ascii_lowercase();
        if lname == "accept" {
            self.accept_read.store(true, Ordering::SeqCst);
        }
        self.headers.iter().find(|(k, _)| *k == lname).map(|(_, v)| v.as_str())
    }

    /// The `Accept` header value, if any.
    pub fn accept(&self) -> Option<&str> {
        self.header("accept")
    }

    /// Did a verb ask for `Accept`, whether or not one was sent?
    pub(crate) fn accept_read(&self) -> bool {
        self.accept_read.load(Ordering::SeqCst)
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

    pub(crate) fn set_http_response(&self, status: u16, headers: Vec<(String, String)>) {
        *self.http_response.lock_safe() = Some((status, headers));
    }

    pub(crate) fn set_location_text(&self, text: Option<String>) {
        *self.location_text.lock_safe() = text;
    }

    /// The `Location` text the root frame's verb set, before it was resolved.
    pub(crate) fn location_text(&self) -> Option<String> {
        self.location_text.lock_safe().clone()
    }

    /// The status and fields the root frame set, if it returned successfully.
    pub(crate) fn http_response(&self) -> Option<HttpResponse> {
        self.http_response.lock_safe().clone()
    }

    /// Record the `produces` of the definition this request's root run ran. Exactly one root
    /// records per request context; the first record wins only as a guard.
    pub fn record_ran_produces(&self, produces: Option<String>) {
        self.ran_produces.lock_safe().get_or_insert(produces);
    }

    /// The `produces` of the definition that ran (`None` when the definition has none, or
    /// when no root run recorded one).
    pub fn ran_produces(&self) -> Option<String> {
        self.ran_produces.lock_safe().clone().flatten()
    }

    /// ADR-0083: record that this invocation's call tree read object `path` through
    /// the `object` capability. Idempotent (a `HashSet`); a no-op past
    /// [`MAX_TRACKED_READS`] distinct paths, which instead flips the capped flag
    /// [`read_paths`](Self::read_paths) reports.
    pub fn record_read(&self, path: &str) {
        let mut set = self.read_paths.lock_safe();
        if set.contains(path) {
            return;
        }
        if set.len() >= MAX_TRACKED_READS {
            *self.read_paths_capped.lock_safe() = true;
            return;
        }
        set.insert(path.to_string());
    }

    /// The recorded read-set: `(paths, capped)`. `paths` is UNFILTERED (the
    /// disclosure filter is the emission site's job) and unsorted-input but returned
    /// sorted for a deterministic header. `capped` is true iff
    /// [`MAX_TRACKED_READS`] was hit, meaning `paths` is known INCOMPLETE — callers
    /// must not compute a coarse ancestor from it in that case (see the constant's
    /// doc).
    pub fn read_paths(&self) -> (Vec<String>, bool) {
        let mut v: Vec<String> = self.read_paths.lock_safe().iter().cloned().collect();
        v.sort();
        (v, *self.read_paths_capped.lock_safe())
    }
}

/// Record on the current request that its worker's outcome is unknown: it may have committed before it
/// was lost (ADR-0161 D21).
pub(crate) fn mark_unknown_outcome() {
    if let Some(c) = current() {
        c.mark_unknown_outcome();
    }
}

/// Record on the current request that a worker's root frame answered with a declared property's refusal.
pub(crate) fn mark_property_refusal() {
    if let Some(c) = current() {
        c.mark_property_refusal();
    }
}

/// Record on the current request that the root frame refused to run because the code of `route` could not be read.
pub(crate) fn mark_store_fault(route: &str, fault: crate::registry::CodeFault) {
    if let Some(c) = current() {
        c.mark_store_fault(route, fault);
    }
}

/// The `readers:<path>` resolver for one request's invocation gates: one ask per (principal, path), a walk
/// that could not tell remembered as that, and no memo without a live request (ADR-0108 D7, "Cost").
pub(crate) struct RequestScopedReaders<'a>(pub &'a dyn ReadersResolver);

impl ReadersResolver for RequestScopedReaders<'_> {
    fn principal_can_read(&self, path: &str, principal: &Principal) -> Decision {
        let Some(ctx) = current() else {
            return self.0.principal_can_read(path, principal);
        };
        if let Some(v) = ctx.readers_memo_get(path, principal) {
            return v;
        }
        let v = self.0.principal_can_read(path, principal);
        ctx.readers_memo_put(path, principal, v);
        v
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

/// The current request context, if running within [`with_request`]'s closure —
/// true for the ROOT frame and every composed sub-frame beneath it (thread-local,
/// not per-`HostState`; see the module doc).
pub fn current() -> Option<Arc<RequestContext>> {
    CURRENT.with(|c| c.borrow().clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_read_dedupes_and_sorts() {
        let ctx = RequestContext::new("GET", Vec::new());
        ctx.record_read("b/2");
        ctx.record_read("a/1");
        ctx.record_read("b/2"); // duplicate — the set stays size 2
        let (paths, capped) = ctx.read_paths();
        assert_eq!(paths, vec!["a/1".to_string(), "b/2".to_string()]);
        assert!(!capped);
    }

    /// Answers `true` for subject "alice" and counts the asks per path.
    struct CountingReaders(Mutex<Vec<String>>);
    impl ReadersResolver for CountingReaders {
        fn principal_can_read(&self, path: &str, principal: &Principal) -> Decision {
            self.0.lock_safe().push(path.to_string());
            (principal.subject.as_deref() == Some("alice")).into()
        }
    }

    fn who(subject: &str) -> Principal {
        Principal { subject: Some(subject.to_string()), ..Default::default() }
    }

    #[test]
    fn readers_memo_answers_each_principal_and_path_once_per_request() {
        let inner = CountingReaders(Mutex::new(Vec::new()));
        let memo = RequestScopedReaders(&inner);
        let mut owner_hop = who("alice");
        owner_hop.roles.push("editor".to_string());
        let ctx = Arc::new(RequestContext::new("GET", Vec::new()));
        with_request(ctx, || {
            for _ in 0..3 {
                assert!(memo.principal_can_read("a/x", &who("alice")).admits());
                assert!(
                    !memo.principal_can_read("a/x", &who("bob")).admits(),
                    "bob is not answered from alice's entry"
                );
                // The same subject with other attributes (a runs_as=owner hop) is another principal.
                assert!(memo.principal_can_read("a/x", &owner_hop).admits());
                assert!(memo.principal_can_read("a/y", &who("alice")).admits());
            }
        });
        let asked = inner.0.lock_safe().clone();
        assert_eq!(asked, ["a/x", "a/x", "a/x", "a/y"], "one ask per distinct (principal, path)");
    }

    #[test]
    fn readers_memo_caps_at_max_memoized_readers_and_stored_pairs_keep_answering() {
        let inner = CountingReaders(Mutex::new(Vec::new()));
        let memo = RequestScopedReaders(&inner);
        with_request(Arc::new(RequestContext::new("GET", Vec::new())), || {
            for i in 0..MAX_MEMOIZED_READERS {
                assert!(memo.principal_can_read(&format!("a/{i}"), &who("alice")).admits());
            }
            assert_eq!(inner.0.lock_safe().len(), MAX_MEMOIZED_READERS);
            // A stored pair answers from the memo.
            assert!(memo.principal_can_read("a/0", &who("alice")).admits());
            assert_eq!(inner.0.lock_safe().len(), MAX_MEMOIZED_READERS, "a stored pair is not asked again");
            // A pair past the cap is asked every time, and still answered.
            assert!(memo.principal_can_read("a/over", &who("alice")).admits());
            assert!(memo.principal_can_read("a/over", &who("alice")).admits());
            assert!(!memo.principal_can_read("a/over", &who("bob")).admits());
            assert_eq!(inner.0.lock_safe().len(), MAX_MEMOIZED_READERS + 3, "past the cap each ask walks");
        });
    }

    #[test]
    fn readers_memo_never_outlives_its_request() {
        let inner = CountingReaders(Mutex::new(Vec::new()));
        let memo = RequestScopedReaders(&inner);
        for _ in 0..2 {
            with_request(Arc::new(RequestContext::new("GET", Vec::new())), || {
                assert!(memo.principal_can_read("a/x", &who("alice")).admits());
                assert!(memo.principal_can_read("a/x", &who("alice")).admits());
            });
        }
        assert_eq!(inner.0.lock_safe().len(), 2, "each request asks once");
        // No live request: nothing is remembered.
        assert!(memo.principal_can_read("a/x", &who("alice")).admits());
        assert!(memo.principal_can_read("a/x", &who("alice")).admits());
        assert_eq!(inner.0.lock_safe().len(), 4);
    }

    #[test]
    fn record_read_is_a_no_op_with_no_live_request() {
        // `current()` outside `with_request` is `None`; a caller (`observe_read` in
        // `wasm_exec/data.rs`) must treat that as inert, not a panic.
        assert!(current().is_none());
    }

    #[test]
    fn current_is_visible_from_a_nested_closure_for_the_whole_with_request_scope() {
        // The property the read-set collector depends on: the thread-local is not
        // scoped to just the immediate closure body — it is visible to anything
        // called transitively within it, modeling a composed sub-frame's reads
        // landing on the SAME context the root frame reads back afterward.
        let ctx = Arc::new(RequestContext::new("GET", Vec::new()));
        let seen = with_request(ctx.clone(), || {
            fn nested() -> bool {
                current().is_some()
            }
            nested()
        });
        assert!(seen, "current() must resolve inside a nested call");
        assert!(current().is_none(), "cleared once with_request returns");
    }

    #[test]
    fn record_read_caps_at_max_tracked_reads_and_flips_capped() {
        let ctx = RequestContext::new("GET", Vec::new());
        for i in 0..MAX_TRACKED_READS {
            ctx.record_read(&format!("p/{i}"));
        }
        let (paths, capped) = ctx.read_paths();
        assert_eq!(paths.len(), MAX_TRACKED_READS);
        assert!(!capped, "exactly at the cap, not yet OVER it");

        // One more DISTINCT path pushes past the cap: dropped, and `capped` flips.
        ctx.record_read("one-too-many");
        let (paths, capped) = ctx.read_paths();
        assert_eq!(paths.len(), MAX_TRACKED_READS, "the extra path was NOT recorded");
        assert!(capped);

        // A path already tracked is still a cheap no-op past the cap (no growth,
        // no incorrectly flipping `capped` off).
        ctx.record_read("p/0");
        let (paths, capped) = ctx.read_paths();
        assert_eq!(paths.len(), MAX_TRACKED_READS);
        assert!(capped);
    }
}
