//! Verb invocation, idempotency, and asynchronous operations.
//!
//! `GET` function / `POST` action invocation (with a weak ETag + If-None-Match
//! for cacheable functions and Idempotency-Key replay for actions), the AIP-151
//! async-operation resources (start/poll/cancel), and `produced_response` — which
//! stamps a verb's declared output media type plus the nosniff/CSP hardening.

use super::*;
use crate::sync::LockExt as _;

use axum::http::HeaderName;

use crate::claim_limiter::Admission;
use crate::delegation::Delegation;
use crate::failure::Failure;
use crate::http_util::{
    claim_unavailable_problem, failed_verb_problem, request_in_flight_problem, restact_status_for, ItemId,
};
use crate::http_verb::webhook::account::CostAccount;
use crate::http_verb::webhook::verify::{AuditReason, DeliveryOutcome};
use crate::management::{may_replace_code, may_replace_code_in};
use crate::query_params::ParsedQuery;
use crate::shared_state::{IdemOutcome, OpCreate, OpError, OperationView};

/// A 128-bit unguessable token (URL-safe base64) — the unpredictable suffix of an
/// async-operation id (M3). `getrandom` reads the OS CSPRNG; on the (practically
/// impossible) failure the bytes stay zero, but the monotonic counter prefix still
/// guarantees uniqueness, so id generation never panics.
pub(crate) fn random_op_suffix() -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    let mut b = [0u8; 16];
    // `getrandom::fill` is the 0.3+ name for what 0.2 called `getrandom::getrandom`
    // — same OS-CSPRNG read, same `Result`, same never-panics contract here.
    let _ = getrandom::fill(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

/// Run a wasm invocation on the blocking pool under the global in-flight cap (M2).
/// The owned semaphore permit is moved INTO the blocking task, so it is held for
/// the wasm's actual duration and released only when the wasm finishes — even if
/// the awaiting future is dropped (e.g. by the request timeout). This bounds
/// concurrent wasm execution independently of the HTTP request, so a burst of slow
/// invocations cannot pin the blocking pool. Waiters queue on the semaphore in the
/// async context (no blocking thread consumed while waiting).
/// `restact.invoke.inflight` (D5, §6-5): wraps the owned permit so the gauge
/// decrements on EVERY exit path — normal return, or a panic unwinding
/// through the blocking closure — never only the happy path.
pub(crate) struct InflightPermit(Option<Arc<Gauged>>);

struct Gauged(#[allow(dead_code, reason = "held for its drop")] tokio::sync::OwnedSemaphorePermit);

impl Drop for Gauged {
    fn drop(&mut self) {
        crate::telemetry::facade::record_invoke_inflight(-1);
    }
}

impl InflightPermit {
    fn new(permit: Option<tokio::sync::OwnedSemaphorePermit>) -> Self {
        Self(permit.map(|p| Arc::new(Gauged(p))))
    }

    /// A share of the permit, which is released when the last holder drops it.
    pub(crate) fn share(&self) -> Option<Hold> {
        self.0.clone().map(|permit| permit as Hold)
    }
}

/// Something a request holds that work outliving it must keep: its wasm permit or its principal slot.
pub(crate) type Hold = Arc<dyn std::any::Any + Send + Sync>;

thread_local! {
    static LENT: std::cell::RefCell<Vec<Hold>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Ends the lending of [`lend`] when dropped.
pub(crate) struct Lent(usize);

impl Drop for Lent {
    fn drop(&mut self) {
        // Dropped outside the borrow, since a hold's drop runs code of its own.
        let ended = LENT.with(|lent| lent.borrow_mut().split_off(self.0));
        drop(ended);
    }
}

/// Make `holds` available to [`lent`] on this thread while the guard lives.
pub(crate) fn lend(holds: impl IntoIterator<Item = Option<Hold>>) -> Lent {
    LENT.with(|lent| {
        let mut lent = lent.borrow_mut();
        let before = lent.len();
        lent.extend(holds.into_iter().flatten());
        Lent(before)
    })
}

/// [`lend`] a request's principal slot, if it has one.
pub(crate) fn lend_slot(slot: &Option<crate::principal_inflight::Slot>) -> Lent {
    lend([slot.as_ref().map(crate::principal_inflight::Slot::share)])
}

/// What the request running on this thread holds.
pub(crate) fn lent() -> Vec<Hold> {
    LENT.with(|lent| lent.borrow().clone())
}

/// Take an in-flight wasm permit (waiting at most `wait`, if given). `None` means the
/// wait elapsed with the host still saturated. The gauge counts the permit from here.
pub(crate) async fn acquire_wasm_permit(
    limiter: &Arc<tokio::sync::Semaphore>,
    wait: Option<std::time::Duration>,
) -> Option<InflightPermit> {
    // `acquire_owned` only errors if the semaphore is closed, which we never do.
    let acquire = limiter.clone().acquire_owned();
    let permit = match wait {
        None => acquire.await.ok(),
        Some(d) => tokio::time::timeout(d, acquire).await.ok()?.ok(),
    };
    if permit.is_some() {
        crate::telemetry::facade::record_invoke_inflight(1);
    }
    Some(InflightPermit::new(permit))
}

/// Take an in-flight wasm permit, waiting without a bound, unless `ct` is cancelled first. `None` means
/// cancelled with no permit taken.
pub(crate) async fn acquire_wasm_permit_cancellable(
    limiter: &Arc<tokio::sync::Semaphore>,
    ct: &tokio_util::sync::CancellationToken,
) -> Option<InflightPermit> {
    tokio::select! {
        biased;
        _ = ct.cancelled() => None,
        p = acquire_wasm_permit(limiter, None) => p,
    }
}

/// Take an in-flight wasm permit without waiting; `None` means the host is saturated.
pub(crate) fn try_acquire_wasm_permit(limiter: &Arc<tokio::sync::Semaphore>) -> Option<InflightPermit> {
    let permit = limiter.clone().try_acquire_owned().ok()?;
    crate::telemetry::facade::record_invoke_inflight(1);
    Some(InflightPermit::new(Some(permit)))
}

pub(crate) async fn run_wasm_blocking<F, R>(
    limiter: &Arc<tokio::sync::Semaphore>,
    f: F,
) -> Result<R, tokio::task::JoinError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let permit = acquire_wasm_permit(limiter, None).await.unwrap_or(InflightPermit::new(None));
    run_with_permit(permit, f).await
}

/// Run a covered store read on the blocking pool, holding its read permit until the read returns
/// (ADR-0175). The permit moves into the blocking task, so a request dropped after the hop leaves it with
/// the running read. Store calls park their thread on PostgreSQL, so they must not run on a runtime worker.
pub(crate) async fn run_blocking_read<F, R>(
    permit: crate::read_limiter::ReadPermit,
    f: F,
) -> Result<R, tokio::task::JoinError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    hop_holding(permit, move || {
        read_pause();
        f()
    })
    .await
}

/// [`run_blocking_read`], handing the permit back with the result so one permit can cover several
/// consecutive hops of one request. A dropped request still leaves the permit with the running read.
pub(crate) async fn run_blocking_read_keeping<F, R>(
    permit: crate::read_limiter::ReadPermit,
    f: F,
) -> Result<(R, crate::read_limiter::ReadPermit), tokio::task::JoinError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    hop_holding((), move || {
        read_pause();
        let r = f();
        (r, permit)
    })
    .await
}

/// Debug builds only: a script-driven pause inside a covered read while it holds its permit, so a black-box
/// suite can fill the limiter. It parks only once `<dir>/arm` exists; then it writes `<dir>/reached` and
/// waits (20 ms polls, at most 60 s) for `<dir>/release`. Absent from a release build.
#[cfg(debug_assertions)]
fn read_pause() {
    let Some(dir) = std::env::var_os("RESTACT_TEST_READ_PAUSE_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    if !dir.join("arm").exists() {
        return;
    }
    let _ = std::fs::write(dir.join("reached"), b"");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !dir.join("release").exists() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(not(debug_assertions))]
fn read_pause() {}

/// Run `f` on the blocking pool holding an already-acquired permit (released when it ends).
pub(crate) async fn run_with_permit<F, R>(permit: InflightPermit, f: F) -> Result<R, tokio::task::JoinError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let held = permit.share();
    hop_holding(permit, move || {
        let _lent = lend([held]);
        f()
    })
    .await
}

/// Run a registration store write on the blocking pool. A store call parks its thread (an fsync on the
/// filesystem store, a database round trip on PostgreSQL), so it must never run on a runtime worker; the
/// span and dispatcher cross into the closure like every other hop.
pub(crate) async fn run_store_blocking<F, R>(f: F) -> Result<R, tokio::task::JoinError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    hop_holding((), f).await
}

/// The blocking hop, with `guard` held inside the closure until `f` ends.
async fn hop_holding<G, F, R>(guard: G, f: F) -> Result<R, tokio::task::JoinError>
where
    G: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    // ADR-0100 D4 "the one non-obvious wiring step": `spawn_blocking` does
    // NOT propagate the current `tracing` span implicitly across the thread
    // hop. Two things must cross, not one: the SPAN (so a new span/event
    // created inside the closure gets the right parent) via
    // `tracing::Span::current()`, entered inside the closure, AND the
    // DISPATCH (subscriber) itself via `tracing::dispatcher::get_default`/
    // `with_default` — a test-installed `tracing::subscriber::set_default`
    // override is thread-local (`tracing-core`'s `CURRENT_STATE`), so
    // without also carrying the dispatch, a new span/event minted inside
    // the closure resolves the AMBIENT (global-or-none) dispatcher on the
    // blocking-pool's OS thread instead, and is silently never recorded by
    // a thread-local-only subscriber like the test capture layer. Its own
    // pin, `spans_tests.rs::spawn_blocking_carries_the_calling_span_into_the_blocking_closure`.
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&dispatch, || {
            let _entered = span.enter();
            let _guard = guard; // held until the closure completes
            crate::wasm_exec::on_blocking_pool(f)
        })
    })
    .await
}

fn actor_of(delegation: &Option<Delegation>) -> Option<String> {
    delegation.as_ref().map(|d| d.actor.clone())
}

/// A failed run, with the `restact_failure` member its caller may read.
struct Failed {
    error: InvokeError,
    member: Option<serde_json::Value>,
}

/// Text made on lent authority stays with the owner who lent it, after a reown too (ADR-0214).
fn lender_admits(principal: &Principal, failure: &Failure) -> bool {
    !failure.placed().2 || crate::policy::Subject::Owner.matches(principal, failure.owner())
}

impl Failed {
    /// The authority test reads the store, so it has a blocking hop of its own, after the run has given its wasm
    /// permit back. The caller's in-flight slot is held until the test ends.
    async fn tested(
        state: &Arc<AppState>,
        principal: &Principal,
        delegation: Option<Delegation>,
        slot: Option<crate::principal_inflight::Slot>,
        error: InvokeError,
    ) -> Self {
        let InvokeError::VerbFailed(failure) = &error else {
            return Self { error, member: None };
        };
        let Some(member) = failure.member().filter(|_| lender_admits(principal, failure)) else {
            return Self { error, member: None };
        };
        let (st, principal, failure) = (state.clone(), principal.clone(), failure.clone());
        let admitted = hop_holding(slot, move || {
            let (route, code_sha, lent) = failure.placed();
            may_replace_code(&st, &principal, &delegation, route, code_sha, lent)
        })
        .await;
        // A test that did not finish admits nobody.
        Self { error, member: matches!(admitted, Ok(true)).then_some(member) }
    }

    fn into_problem(self, route: &str) -> Response {
        match (self.error, self.member) {
            (InvokeError::VerbFailed(failure), Some(member)) => failed_verb_problem(route, &failure, member),
            (error, _) => invoke_error_to_problem(route, error),
        }
    }
}

/// Invoke a verb (runs on the blocking pool; enforces method/kind, policy, and
/// quota inside the executor).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn invoke_op(
    state: &Arc<AppState>,
    route: &str,
    required: VerbKind,
    principal: Principal,
    body: Bytes,
    // A function evaluates both headers against its output tag; an action is never
    // handed any (the handler refuses them first).
    pre: Preconditions,
    headers: Vec<(String, String)>,
    // The request's own delegation: its actor stamps the call tree's writes (ADR-0109 D6 a), and a failure's
    // text is tested with it (ADR-0214).
    delegation: Option<Delegation>,
    // ADR-0187: the request's write scope, if it carried one; it bounds every write of the call tree.
    write_scope: Option<Arc<crate::write_scope::WriteScope>>,
    // When the request ends; a first-use compile of a stored component stops by it (ADR-0164 D4).
    deadline: Option<std::time::Instant>,
    // The request's decoded query: admitted against the verb after the execute, kind and quota checks.
    query: Arc<crate::query_params::ParsedQuery>,
    // What accessor dispatch says about the request; a verb route passes the default.
    marks: crate::request::EdgeMarks,
) -> Response {
    let input = body.to_vec();
    let st = state.clone();
    let route2 = route.to_string();
    // Request context (ADR-0052/0053): the verb (native) may read the method/headers
    // (Accept, federation Signature, …) and set a per-invocation `Content-Type`. It
    // also collects the ADR-0083 read-set, which `run_read_set` turns into the
    // `Restact-Read-Set`(`-Coarse`) header once the verb has run.
    let method = if required == VerbKind::Function { "GET" } else { "POST" };
    let mut reqctx = crate::request::RequestContext::new(method, headers);
    reqctx.bare_read = marks.bare_read;
    reqctx.operator_unchosen = marks.operator_unchosen;
    let reqctx = std::sync::Arc::new(reqctx);
    let reqctx2 = reqctx.clone();
    let reqctx3 = reqctx.clone();
    let requesting_principal = principal.clone();
    let slot = match state.principal_inflight.try_acquire(state, &principal, route) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let actor = actor_of(&delegation);
    let result = run_wasm_blocking(&state.wasm_limiter, move || {
        let _lent = lend_slot(&slot);
        let account = CostAccount::principal(principal.label());
        let res = crate::request::with_request(reqctx2, || {
            // Inside the request scope: the check and the run's execute gate share one `readers:` lookup (ADR-0108 D7).
            if let Some(e) = st.exec.query_refusal(&route2, required, &principal, &account, &query) {
                return Err(e);
            }
            crate::delegation::with_invoke_delegated(actor.is_some(), || {
                crate::delegation::with_invoke_actor(actor, || {
                    crate::write_scope::with_invoke_write_scope(write_scope, || {
                        crate::wasm_exec::with_request_deadline(deadline, || {
                            st.exec.invoke(&route2, Some(required), &principal, input)
                        })
                    })
                })
            })
        });
        let res = res.map(|bytes| {
            let chosen = response_media_type(&reqctx3);
            // A function (GET) is safe + cacheable: a weak `ETag` over the output, with `If-Match` /
            // `If-None-Match` evaluated against it (restact#659).
            let validated = (required == VerbKind::Function).then(|| {
                // A verb that read `Accept` chose its representation by it (RFC 9110 §12.5.5): the media type
                // is then part of the validator and `Vary` names the field.
                let negotiated = reqctx3.accept_read();
                let etag = if negotiated {
                    http_etag(served_media_type(chosen.as_deref()), "", "", &bytes)
                } else {
                    format!("W/\"{}\"", store::sha256_hex(&bytes))
                };
                let verdict = pre.evaluate_read(Some(&etag));
                (etag, negotiated, verdict)
            });
            // A `304` or a refusal sends no read set, so it costs no reads.
            let read_set = match &validated {
                Some((_, _, Err(_))) => ReadSetHeader::None,
                _ => run_read_set(&st, &reqctx3, chosen, &principal, deadline),
            };
            (bytes, validated, read_set)
        });
        (res, slot)
    })
    .await;
    let result = match result {
        Ok((Ok(answer), _)) => Ok(Ok(answer)),
        Ok((Err(error), slot)) => Ok(Err(Failed::tested(state, &requesting_principal, delegation, slot, error).await)),
        Err(join) => Err(join),
    };
    #[cfg(test)]
    crate::tests::http_tests::after_run_seam(route);
    let chosen = response_media_type(&reqctx);
    match result {
        Ok(Ok((bytes, validated, read_set))) => {
            if let Some((etag, negotiated, verdict)) = validated {
                let vary = HeaderValue::from_static(if negotiated { "Authorization, Accept" } else { "Authorization" });
                match verdict {
                    Ok(()) => {}
                    Err(crate::preconditions::ReadPrecondition::Invalid(m)) => {
                        return problem(StatusCode::BAD_REQUEST, "invalid-input", m, route);
                    }
                    Err(crate::preconditions::ReadPrecondition::Failed) => {
                        return problem(
                            StatusCode::PRECONDITION_FAILED,
                            "precondition-failed",
                            format!("If-Match did not match the output of /act/{route}"),
                            route,
                        );
                    }
                    Err(crate::preconditions::ReadPrecondition::NotModified) => {
                        let mut r = empty_response(StatusCode::NOT_MODIFIED);
                        if let Ok(hv) = HeaderValue::from_str(&etag) {
                            r.headers_mut().insert(ETAG, hv);
                        }
                        // The same cache marking as the 200 below.
                        r.headers_mut()
                            .insert(axum::http::header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
                        r.headers_mut().insert(axum::http::header::VARY, vary);
                        return measured_response(&reqctx, r);
                    }
                }
                let mut resp = produced_response_with_read_set(bytes, chosen.clone(), read_set);
                if let Ok(hv) = HeaderValue::from_str(&etag) {
                    resp.headers_mut().insert(ETAG, hv);
                }
                // MOD-S1: a function's output may depend on the caller's identity
                // (the `identity` capability) or ACL-filtered object data, so a SHARED
                // cache MUST NOT serve one caller's representation to another. Mark it
                // `private` and `Vary` on Authorization; the ETag still enables a safe
                // per-client revalidation. (A genuinely caller-independent verb is a
                // future opt-in to public caching.)
                resp.headers_mut()
                    .insert(axum::http::header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
                resp.headers_mut().insert(axum::http::header::VARY, vary);
                return measured_response(&reqctx, resp);
            }
            measured_response(&reqctx, produced_response_with_read_set(bytes, chosen, read_set))
        }
        Ok(Err(failed)) => failed.into_problem(route),
        Err(join) => {
            // The panic text can carry store detail, so the client gets a fixed one.
            tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, route = %crate::egress::escape_field(route), "execution task failed: {join}");
            problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the execution task failed".to_string(), route)
        }
    }
}

/// Only a fresh execution carries a measurement to the HTTP edge. A replay has no request tree.
fn measured_response(ctx: &crate::request::RequestContext, mut resp: Response) -> Response {
    if let Some(m) = ctx.measured_fuel.get() {
        resp.extensions_mut().insert(m.clone());
    }
    resp
}

/// RAII claim on an in-flight Idempotency-Key. Inserting `Pending` reserves the key for
/// single-flight; this guard releases it unless the run committed a result. The run that
/// executes the action owns it, not the request future: a dropped request (timeout,
/// disconnect) does not stop the verb, so releasing then would let a retry run the side
/// effect a second time. The end of that run settles the key either way.
struct IdemClaim {
    state: Arc<AppState>,
    ck: String,
    committed: bool,
}

/// Run a release (`f`) as a finishing hop: it waits for a claim-limiter permit with no deadline, so it is
/// never refused, then runs on the blocking pool. A release is a store call, so it never runs on a runtime
/// worker (ADR-0183 D5).
async fn release_hop<F>(state: Arc<AppState>, f: F)
where
    F: FnOnce(&AppState) + Send + 'static,
{
    let permit = state.claim_limiter.finish().await;
    // A panicking release has nothing left to settle.
    let _ = hop_holding(permit, move || f(&state)).await;
}

/// Run `f` as a detached finishing hop when a runtime is reachable, else inline: only a guard dropped
/// outside any runtime (shutdown) reaches the inline path.
fn release_detached<F>(state: Arc<AppState>, f: F)
where
    F: FnOnce(&AppState) + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(rt) => {
            rt.spawn(release_hop(state, f));
        }
        Err(_) => f(&state),
    }
}

impl IdemClaim {
    fn disarm(&mut self) {
        self.committed = true;
    }

    /// Give the claim up from inside a blocking closure: a direct call, since the wasm permit already
    /// bounds that thread. A `Done` result a racing path already committed under this key is left in place;
    /// that distinction lives inside the `SharedState` impl.
    fn release_inline(&mut self) {
        if !std::mem::replace(&mut self.committed, true) {
            self.state.shared.idem_release(&self.ck);
        }
    }

    /// Give the claim up from async code and wait for it, so a retry right after a refusal never meets this
    /// request's own stale claim. The release is a spawned task, so it finishes even if the request is
    /// dropped while it waits.
    async fn release(mut self) {
        if std::mem::replace(&mut self.committed, true) {
            return;
        }
        let (state, ck) = (self.state.clone(), self.ck.clone());
        let task = tokio::spawn(release_hop(state, move |s| s.shared.idem_release(&ck)));
        let _ = task.await;
    }
}

impl Drop for IdemClaim {
    fn drop(&mut self) {
        if std::mem::replace(&mut self.committed, true) {
            return;
        }
        // Cancelled, or a closure panicked: release without waiting, on whatever thread this is.
        let ck = std::mem::take(&mut self.ck);
        release_detached(self.state.clone(), move |s| s.shared.idem_release(&ck));
    }
}

/// Answer a refusal made after the claim: the claim is released and the release awaited first.
async fn refuse_after_claim(claim: Option<IdemClaim>, resp: Response) -> Response {
    if let Some(c) = claim {
        c.release().await;
    }
    resp
}

/// Why a starting hop did not return a result.
enum StartingHopError {
    /// No permit by the request's deadline: nothing ran.
    Refused(crate::claim_limiter::Refusal),
    /// The closure panicked.
    Join(tokio::task::JoinError),
}

/// One starting hop: wait for a permit within the admission's deadline, then run `f` on the blocking pool
/// holding it. The admission rides through the closure and comes back with the result, so the share slot
/// stays held for the next hop, and for the rest of this one if the request is dropped.
async fn starting_hop<F, R>(adm: Admission, f: F) -> Result<(R, Admission), StartingHopError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let permit = adm.permit().await.map_err(StartingHopError::Refused)?;
    hop_holding(permit, move || (f(), adm)).await.map_err(StartingHopError::Join)
}

/// Longest accepted Idempotency-Key value, in bytes: the key is stored and keyed per request, so an
/// unbounded one would let a caller grow the claim table and its storage keys without limit.
pub(crate) const MAX_IDEMPOTENCY_KEY_BYTES: usize = 255;

/// The request's Idempotency-Key, or a `400 invalid-input` when it exceeds the cap, is not printable
/// ASCII, or is repeated, so no key is silently dropped and the action run unprotected. Measured on
/// the raw header bytes, before any UTF-8 check.
pub(crate) fn idempotency_key(headers: &HeaderMap, route: &str) -> Result<Option<String>, Box<Response>> {
    let refuse = |detail: String| Box::new(problem(StatusCode::BAD_REQUEST, "invalid-input", detail, route));
    let mut fields = headers.get_all("idempotency-key").iter();
    let Some(v) = fields.next() else { return Ok(None) };
    // Several field lines combine into a list, which is not one key; reading only the first would
    // drop the rest unseen.
    if fields.next().is_some() {
        return Err(refuse("the Idempotency-Key header must appear once".to_string()));
    }
    if v.as_bytes().len() > MAX_IDEMPOTENCY_KEY_BYTES {
        return Err(refuse(format!("the Idempotency-Key header is longer than {MAX_IDEMPOTENCY_KEY_BYTES} bytes")));
    }
    let not_printable = || refuse("the Idempotency-Key header must be printable ASCII".to_string());
    if !v.as_bytes().iter().all(|b| (0x20..=0x7e).contains(b)) {
        return Err(not_printable());
    }
    v.to_str().map(|k| Some(k.to_string())).map_err(|_| not_printable())
}

/// Claim (principal, route, key) for single-flight: `Ok` is the held claim, `Err` the response for a
/// replayed result, an in-flight repeat, a key whose first outcome is unknown, a full claim table, a store
/// that cannot answer or a node that cannot take the claim now. The entry is scoped to the route so a key
/// reused against another verb re-executes (ADR-0022). The claim is atomic inside the `SharedState` impl (a
/// lock in-process, `INSERT ... ON CONFLICT` cross-node on PostgreSQL), so two concurrent requests with one
/// key cannot both execute the side effect.
///
/// The store call runs in a blocking hop that holds a claim-limiter permit, and the guard is built in the
/// hop, so a claim the store grants has an owner even if the request is dropped mid-hop (ADR-0183).
async fn idem_gate(
    state: &Arc<AppState>,
    route: &str,
    principal: &Principal,
    key: &str,
    http: bool,
    check: Option<QueryCheck>,
) -> Result<IdemClaim, Box<Response>> {
    let adm = state.claim_limiter.begin(state, principal).await.map_err(|r| Box::new(r.response(route)))?;
    idem_gate_in(state, route, principal, adm, key, http, check).await.map(|(claim, _adm)| claim)
}

/// A call's query and the kind it is made as, for a gate that answers without running the verb (a keyed replay).
#[derive(Clone)]
struct QueryCheck {
    kind: VerbKind,
    query: Arc<ParsedQuery>,
}

impl QueryCheck {
    /// `None` for a query with nothing to admit, so the common call carries no check.
    fn of(kind: VerbKind, query: &Arc<ParsedQuery>) -> Option<Self> {
        (!query.is_trivial_for(kind)).then(|| Self { kind, query: query.clone() })
    }
}

/// What stopped a claim hop: the query's refusal, or the claim's own outcome.
enum ClaimStop {
    Refused(InvokeError),
    Outcome(IdemOutcome),
}

/// [`idem_gate`] inside an admission the caller keeps: the claim hop takes one permit, and the admission
/// comes back with the claim so a start's second hop runs under the same slot and deadline. A `check` is
/// judged in the claim hop before the claim, so a replay is never served to a call whose query is refused.
async fn idem_gate_in(
    state: &Arc<AppState>,
    route: &str,
    principal: &Principal,
    adm: Admission,
    key: &str,
    http: bool,
    check: Option<QueryCheck>,
) -> Result<(IdemClaim, Admission), Box<Response>> {
    let ck = format!("{}\u{0}{}\u{0}{}", principal.label(), route, key);
    let (st, ck2) = (state.clone(), ck);
    let (route2, principal2) = (route.to_string(), principal.clone());
    let hop = starting_hop(adm, move || {
        if let Some(c) = &check {
            let account = CostAccount::principal(principal2.label());
            if let Some(e) = st.exec.query_refusal(&route2, c.kind, &principal2, &account, &c.query) {
                return Err(ClaimStop::Refused(e));
            }
        }
        match st.shared.idem_claim(&ck2) {
            IdemOutcome::Claimed => Ok(IdemClaim { state: st, ck: ck2, committed: false }),
            other => Err(ClaimStop::Outcome(other)),
        }
    })
    .await;
    let outcome = match hop {
        Ok((Ok(claim), adm)) => return Ok((claim, adm)),
        Ok((Err(ClaimStop::Refused(e)), _adm)) => return Err(Box::new(invoke_error_to_problem(route, e))),
        Ok((Err(ClaimStop::Outcome(outcome)), _adm)) => outcome,
        Err(StartingHopError::Refused(r)) => return Err(Box::new(r.response(route))),
        Err(StartingHopError::Join(join)) => {
            // The panic text can carry store detail, so the client gets a fixed one.
            tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, route = %crate::egress::escape_field(route), "idempotency claim task failed: {join}");
            return Err(Box::new(problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "the idempotency claim could not be completed".to_string(),
                route,
            )));
        }
    };
    Err(Box::new(match outcome {
        IdemOutcome::Replay(stored) => replay_response(state, route, stored, http),
        IdemOutcome::InProgress => {
            request_in_flight_problem(format!("a request with Idempotency-Key '{key}' is already in progress"), route)
        }
        IdemOutcome::Unavailable => claim_unavailable_problem(route),
        IdemOutcome::Unknown => stale_claim_problem(route),
        IdemOutcome::Saturated => problem(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "too many in-flight idempotent requests; retry later".to_string(),
            route,
        ),
        IdemOutcome::PrincipalSaturated => problem(
            StatusCode::TOO_MANY_REQUESTS,
            "quota",
            "this caller already has its maximum number of idempotent requests in flight; retry when one finishes"
                .to_string(),
            route,
        ),
        // The hop returns a guard for `Claimed`, so this arm is not reached.
        IdemOutcome::Claimed => {
            problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "claim outcome lost".to_string(), route)
        }
    }))
}

/// A key claimed for longer than the age bound. A node with other limits may still be running it, so this claims
/// only that no outcome was recorded (ADR-0050).
fn stale_claim_problem(route: &str) -> Response {
    problem(
        StatusCode::CONFLICT,
        "conflict",
        "the first request with this Idempotency-Key recorded no outcome; it may have run or may still be running, and this key does not run it again. Find out what happened before sending it under a new one".to_string(),
        route,
    )
}

/// A key whose first request may or may not have run: never run again, and no `Retry-After`.
fn unknown_outcome_problem(route: &str) -> Response {
    problem(
        StatusCode::CONFLICT,
        "conflict",
        "the first request with this Idempotency-Key was lost before it answered and may have run; it is not run again under this key. Find out what happened before sending it under a new one".to_string(),
        route,
    )
}

/// The response for a stored idempotent result: the original synchronous output, the original `202` of
/// an asynchronous start, or the unknown-outcome refusal. An unreadable record is a 500, never served
/// as data; `http` is whether the route is an HTTP verb, which stores envelope v2.
fn replay_response(state: &Arc<AppState>, route: &str, stored: Vec<u8>, http: bool) -> Response {
    // ADR-0187: the record names the scope the original ran under; the replay answers with it, whatever scope (or none)
    // the replaying request carried, and a record that cannot be read is never served as though it were unscoped.
    let Some((scope, inner)) = unwrap_scoped(&stored) else {
        return unreadable_replay(route);
    };
    let mut resp = replay_unwrapped(state, route, inner.to_vec(), http);
    resp.extensions_mut().insert(crate::write_scope::ReplayedScope(scope));
    resp
}

fn replay_unwrapped(state: &Arc<AppState>, route: &str, stored: Vec<u8>, http: bool) -> Response {
    if stored == [ENVELOPE_UNKNOWN] {
        return unknown_outcome_problem(route);
    }
    if let Some(record) = stored.strip_prefix(&[ENVELOPE_REFUSAL]) {
        return match decode_refusal_replay(record) {
            Some((code, detail)) => problem(restact_status_for(code), code, detail.to_string(), route),
            None => unreadable_replay(route),
        };
    }
    if let Some((location, body)) = decode_async_replay(&stored) {
        let mut resp = Response::new(Body::from(body));
        *resp.status_mut() = StatusCode::ACCEPTED;
        resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Ok(v) = HeaderValue::from_str(&location) {
            resp.headers_mut().insert(LOCATION, v);
        }
        return resp;
    }
    let replayed = if http {
        decode_http_replay(&stored).map(|(status, fields, ct, body)| {
            http_verb_response(state, VerbKind::Action, status, &fields, ct, body, ReadSetHeader::None, None, route)
        })
    } else {
        decode_replay(stored).map(|(ct, bytes)| produced_response_with_read_set(bytes, ct, ReadSetHeader::None))
    };
    replayed.unwrap_or_else(|| unreadable_replay(route))
}

fn unreadable_replay(route: &str) -> Response {
    tracing::error!(route = %crate::egress::escape_field(route), "a stored idempotent result does not parse; refusing to replay it");
    problem(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "the stored result for this Idempotency-Key is unreadable".to_string(),
        route,
    )
}

/// The first byte of a stored HTTP-verb envelope (version 2); a v1 envelope opens with the high byte of a
/// length, which is 0 for any media type. Any other first byte is unreadable.
const ENVELOPE_V2: u8 = 2;
/// A stored marker, not a response: the first request's worker was lost and it may have committed, so
/// the key answers `409` and the verb never runs again under it (ADR-0161 D21).
const ENVELOPE_UNKNOWN: u8 = 3;
/// A stored record whose original ran under a write scope (ADR-0187): this byte, the scope's text as a 4-byte
/// big-endian length and the bytes, then the record as it would have been stored unscoped. No other format opens with it
/// (a sync record opens with 0, HTTP v2 with 2, the unknown marker 3, a stored refusal 5, an async start 0xff), and a record stored before
/// the feature opens with one of those, so it reads as unscoped.
const ENVELOPE_SCOPED: u8 = 4;
/// A stored refusal of a declared property (ADR-0020): this byte, then the code and the detail, each length-prefixed.
/// The verb never runs again under the key.
const ENVELOPE_REFUSAL: u8 = 5;

/// The codes a stored refusal may hold. No status is stored: the code names it, so a worker cannot (ADR-0147).
const REFUSAL_CODES: [&str; 2] = ["forbidden", "property-final"];

/// `None` for an error that is no refusal by a property's `acl` or `final`, in process or as a worker reported it.
fn encode_refusal_replay(e: &InvokeError) -> Option<Vec<u8>> {
    let (code, detail) = match e {
        InvokeError::Forbidden(m) => ("forbidden", m.as_str()),
        InvokeError::PropertyFinal(m) => ("property-final", m.as_str()),
        InvokeError::Remote { code, detail, .. } => (code.as_str(), detail.as_str()),
        _ => return None,
    };
    if !REFUSAL_CODES.contains(&code) {
        return None;
    }
    let mut out = vec![ENVELOPE_REFUSAL];
    put_len_prefixed(&mut out, code.as_bytes());
    put_len_prefixed(&mut out, detail.as_bytes());
    Some(out)
}

/// The code and detail of a refusal record less its first byte; `None` for one cut short or holding anything else.
fn decode_refusal_replay(mut rest: &[u8]) -> Option<(&str, &str)> {
    fn field<'a>(b: &mut &'a [u8]) -> Option<&'a str> {
        let n = u32::from_be_bytes(b.get(..4)?.try_into().ok()?) as usize;
        let end = 4usize.checked_add(n)?;
        let text = std::str::from_utf8(b.get(4..end)?).ok()?;
        *b = b.get(end..)?;
        Some(text)
    }
    let (code, detail) = (field(&mut rest)?, field(&mut rest)?);
    (rest.is_empty() && REFUSAL_CODES.contains(&code)).then_some((code, detail))
}

/// `inner`, wrapped with the scope the original ran under; unchanged when it ran unscoped.
fn wrap_scoped(scope: Option<&crate::write_scope::WriteScope>, inner: Vec<u8>) -> Vec<u8> {
    let Some(scope) = scope else { return inner };
    let text = scope.wire_text();
    let mut out = Vec::with_capacity(5 + text.len() + inner.len());
    out.push(ENVELOPE_SCOPED);
    put_len_prefixed(&mut out, text.as_bytes());
    out.extend_from_slice(&inner);
    out
}

/// The scope a record's original ran under (`None`: unscoped) and the record inside. `None` overall for a wrapper that is
/// cut short or holds text that is no scope.
fn unwrap_scoped(stored: &[u8]) -> Option<(Option<HeaderValue>, &[u8])> {
    let Some(rest) = stored.strip_prefix(&[ENVELOPE_SCOPED]) else { return Some((None, stored)) };
    let n = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
    let text = std::str::from_utf8(rest.get(4..4usize.checked_add(n)?)?).ok()?;
    let scope = crate::write_scope::WriteScope::parse_value(text).ok()?;
    Some((Some(scope.echo), &rest[4 + n..]))
}

/// Invoke an action, honoring an Idempotency-Key (F-3): a repeated key replays the original success, or its
/// declared property's refusal, instead of re-executing the side effect.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn invoke_action(
    state: &Arc<AppState>,
    route: &str,
    principal: Principal,
    idem: Option<String>,
    body: Bytes,
    headers: Vec<(String, String)>,
    delegation: Option<Delegation>,
    // ADR-0187: the request's write scope, if it carried one; it bounds every write of the call tree.
    write_scope: Option<Arc<crate::write_scope::WriteScope>>,
    deadline: Option<std::time::Instant>,
    query: Arc<ParsedQuery>,
    marks: crate::request::EdgeMarks,
) -> Response {
    // M3: idempotency replay needs a STABLE identity, which an anonymous caller
    // does not have — every unauthenticated request shares the label "anonymous", so
    // honoring an anonymous Idempotency-Key would let one anonymous caller replay or
    // skip another's action. So an anonymous request ignores the key and just runs.
    let Some(key) = idem.filter(|_| !principal.is_anonymous()) else {
        return invoke_op(
            state,
            route,
            VerbKind::Action,
            principal,
            body,
            Preconditions::default(),
            headers,
            delegation,
            write_scope,
            deadline,
            query,
            marks,
        )
        .await;
    };
    // The claim moves into the blocking closure, so it outlives a dropped request for as long as the
    // verb runs.
    let check = QueryCheck::of(VerbKind::Action, &query);
    let mut claim = match idem_gate(state, route, &principal, &key, false, check).await {
        Ok(c) => c,
        Err(resp) => return *resp,
    };
    let input = body.to_vec();
    let route2 = route.to_string();
    let mut reqctx = crate::request::RequestContext::new("POST", headers);
    reqctx.operator_unchosen = marks.operator_unchosen;
    let reqctx = std::sync::Arc::new(reqctx);
    let reqctx2 = reqctx.clone();
    let requesting_principal = principal.clone();
    let stored_scope = write_scope.clone();
    let slot = match state.principal_inflight.try_acquire(state, &principal, route) {
        Ok(s) => s,
        Err(r) => return refuse_after_claim(Some(claim), r).await,
    };
    let actor = actor_of(&delegation);
    let result = run_wasm_blocking(&state.wasm_limiter, move || {
        let _lent = lend_slot(&slot);
        let res = crate::request::with_request(reqctx2.clone(), || {
            crate::delegation::with_invoke_delegated(actor.is_some(), || {
                crate::delegation::with_invoke_actor(actor, || {
                    crate::write_scope::with_invoke_write_scope(write_scope, || {
                        crate::wasm_exec::with_request_deadline(deadline, || {
                            claim.state.exec.invoke(&route2, Some(VerbKind::Action), &principal, input)
                        })
                    })
                })
            })
        });
        // A failed run records no result, so the key is released and a retry can run. A refusal by a declared
        // property's `acl` or `final` is stored (ADR-0020): a write to another object may have committed before it, so a second run could repeat it.
        let refusal = match &res {
            Err(e) if reqctx2.property_refused() => encode_refusal_replay(e),
            _ => None,
        };
        match &res {
            Ok(bytes) => {
                claim.state.shared.idem_commit(
                    &claim.ck,
                    wrap_scoped(
                        stored_scope.as_deref(),
                        encode_replay(response_media_type(&reqctx2).as_deref(), bytes),
                    ),
                );
                claim.disarm();
            }
            // A worker lost without a reply may have committed: the key stays taken (ADR-0161 D21).
            Err(_) if reqctx2.unknown_outcome() => {
                claim.state.shared.idem_commit(&claim.ck, wrap_scoped(stored_scope.as_deref(), vec![ENVELOPE_UNKNOWN]));
                claim.disarm();
            }
            Err(_) => match refusal {
                Some(stored) => {
                    claim.state.shared.idem_commit(&claim.ck, wrap_scoped(stored_scope.as_deref(), stored));
                    claim.disarm();
                }
                None => claim.release_inline(),
            },
        }
        let read_set = match &res {
            Ok(_) => run_read_set(&claim.state, &reqctx2, response_media_type(&reqctx2), &principal, deadline),
            Err(_) => ReadSetHeader::None,
        };
        (res, read_set, slot)
    })
    .await;
    let result = match result {
        Ok((Ok(bytes), read_set, _)) => Ok(Ok((bytes, read_set))),
        Ok((Err(error), _, slot)) => {
            Ok(Err(Failed::tested(state, &requesting_principal, delegation, slot, error).await))
        }
        Err(join) => Err(join),
    };
    #[cfg(test)]
    crate::tests::http_tests::after_run_seam(route);
    let chosen = response_media_type(&reqctx);
    match result {
        Ok(Ok((bytes, read_set))) => {
            measured_response(&reqctx, produced_response_with_read_set(bytes, chosen, read_set))
        }
        Ok(Err(failed)) => failed.into_problem(route),
        Err(join) => {
            // The panic text can carry store detail, so the client gets a fixed one.
            tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, route = %crate::egress::escape_field(route), "execution task failed: {join}");
            problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the execution task failed".to_string(), route)
        }
    }
}

fn put_len_prefixed(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&u32::try_from(b.len()).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(b);
}

/// Envelope v2: the format byte, the status, the media type, the built header fields, then the body.
fn encode_http_replay(o: &crate::http_verb::frame::HttpOutcome, ct: Option<&str>) -> Vec<u8> {
    let mut out = vec![ENVELOPE_V2];
    out.extend_from_slice(&o.status.to_be_bytes());
    put_len_prefixed(&mut out, ct.unwrap_or("").as_bytes());
    out.extend_from_slice(&u32::try_from(o.headers.len()).unwrap_or(u32::MAX).to_be_bytes());
    for (n, v) in &o.headers {
        put_len_prefixed(&mut out, n.as_bytes());
        put_len_prefixed(&mut out, v.as_bytes());
    }
    out.extend_from_slice(&o.body);
    out
}

type HttpReplay = (u16, Vec<(String, String)>, Option<String>, Vec<u8>);

fn decode_http_replay(stored: &[u8]) -> Option<HttpReplay> {
    fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        let (h, t) = (b.get(..n)?, b.get(n..)?);
        *b = t;
        Some(h)
    }
    fn u32_at(b: &mut &[u8]) -> Option<usize> {
        Some(u32::from_be_bytes(take(b, 4)?.try_into().ok()?) as usize)
    }
    fn string(b: &mut &[u8]) -> Option<String> {
        let n = u32_at(b)?;
        std::str::from_utf8(take(b, n)?).ok().map(str::to_string)
    }
    let mut b = stored;
    if take(&mut b, 1)? != [ENVELOPE_V2] {
        return None;
    }
    let status = u16::from_be_bytes(take(&mut b, 2)?.try_into().ok()?);
    let ct = Some(string(&mut b)?).filter(|c| !c.is_empty());
    let n = u32_at(&mut b)?;
    let mut fields = Vec::new();
    for _ in 0..n {
        let name = string(&mut b)?;
        fields.push((name, string(&mut b)?));
    }
    Some((status, fields, ct, b.to_vec()))
}

/// Whether `route` is a deployed HTTP verb on a host that serves them: it answers with its own status,
/// header fields and body (ADR-0161 D14). Everything else keeps the plain verb response. `Err` where the look-up
/// found no verb and does not count.
pub(crate) fn is_http_route(state: &AppState, route: &str) -> Result<bool, InvokeError> {
    if state.http_verbs.is_none() {
        return Ok(false);
    }
    let note = lookup_note(state);
    match state.exec.verb_info(route) {
        Some(i) => Ok(i.http.is_some()),
        None => miss_refusal(state, note).map_or(Ok(false), Err),
    }
}

/// What a look-up that may find no verb is judged against. Take it before the look-up.
#[derive(Clone, Copy)]
pub(crate) struct LookupNote {
    registry: u64,
    /// Whether a reset was wiping or reseeding then.
    reset: bool,
}

pub(crate) fn lookup_note(state: &AppState) -> LookupNote {
    // The registry is read first: a reset that starts between the two reads then changes it.
    LookupNote { registry: state.exec.lookup_note(), reset: state.reset_gate.reset_marked() }
}

/// Why a look-up that found no verb does not count: a reset was wiping or reseeding at `note` or is now, since it
/// reseeds with a ready registry, or the registry was not ready at `note` or has changed since. `None`: no verb
/// was there.
pub(crate) fn miss_refusal(state: &AppState, note: LookupNote) -> Option<InvokeError> {
    if note.reset || state.reset_gate.reset_marked() {
        return Some(InvokeError::from(crate::registry::Unready::Rebuilding));
    }
    state.exec.miss_refusal(note.registry)
}

/// [`miss_refusal`] as the response.
pub(crate) fn miss_response(state: &AppState, note: LookupNote, instance: &str) -> Option<Response> {
    miss_refusal(state, note).map(|e| invoke_error_to_problem(instance, e))
}

/// The entry for a `:verb` route request: it carries the raw header map when the host serves HTTP
/// verbs, so the executor can extract the declared fields once the record resolves (ADR-0161 D12).
pub(crate) fn route_entry(
    state: &AppState,
    method: &str,
    uri: &axum::http::Uri,
    headers: &axum::http::HeaderMap,
) -> crate::http_verb::frame::HttpEntry {
    let target = uri.path_and_query().map_or("/", |p| p.as_str());
    let entry = crate::http_verb::frame::HttpEntry::new(method).with_target(target);
    match &state.http_verbs {
        Some(cfg) => entry.with_request(headers, cfg),
        None => entry,
    }
}

/// The weak ETag of an HTTP verb's `200`: the SHA-256 of the length-prefixed media type, content language,
/// built disposition and body, so a changed header field is a changed representation (D14).
fn http_etag(ct: &str, language: &str, disposition: &str, body: &[u8]) -> String {
    let mut framed = Vec::with_capacity(16 + ct.len() + language.len() + disposition.len() + body.len());
    for part in [ct.as_bytes(), language.as_bytes(), disposition.as_bytes(), body] {
        put_len_prefixed(&mut framed, part);
    }
    format!("W/\"{}\"", store::sha256_hex(&framed))
}

/// Build the response of an HTTP verb from what its root frame answered (ADR-0161 D14): the verb's
/// status, fields and body under the host's cache marking, a validator on a function's `200`, and the
/// output hardening last, which may force the disposition to an attachment while keeping the file name.
#[allow(clippy::too_many_arguments)]
fn http_verb_response(
    state: &Arc<AppState>,
    kind: VerbKind,
    status: u16,
    fields: &[(String, String)],
    chosen: Option<String>,
    body: Vec<u8>,
    read_set: ReadSetHeader,
    pre: Option<&Preconditions>,
    route: &str,
) -> Response {
    let body = Bytes::from(body);
    let sent_as = chosen.clone().unwrap_or_else(|| "application/octet-stream".to_string());
    let mut resp = produced_response_with_read_set(Vec::new(), chosen, read_set);
    *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    resp.extensions_mut().insert(HttpVerbResponse);
    let (mut verb_disposition, mut verb_cache) = (None, None);
    for (n, v) in fields {
        let Ok(hv) = HeaderValue::from_str(v) else { continue };
        match n.to_ascii_lowercase().as_str() {
            "location" => {
                resp.headers_mut().insert(axum::http::header::LOCATION, hv);
            }
            "content-language" => {
                resp.headers_mut().insert(axum::http::header::CONTENT_LANGUAGE, hv);
            }
            "content-disposition" => verb_disposition = Some(v.as_str()),
            "cache-control" => verb_cache = Some(v.as_str()),
            _ => {}
        }
    }
    // Hardening has already run on the produced response: a disposition it forced wins over the verb's,
    // rebuilt as an attachment that keeps the verb's file name.
    let disposition = match verb_disposition {
        Some(v) => Some(crate::http_util::sent_disposition(&sent_as, v)),
        None => resp.headers().contains_key(axum::http::header::CONTENT_DISPOSITION).then(|| "attachment".to_string()),
    };
    if let Some(hv) = disposition.as_deref().and_then(|d| HeaderValue::from_str(d).ok()) {
        resp.headers_mut().insert(axum::http::header::CONTENT_DISPOSITION, hv);
    }
    let cache_control = if kind == VerbKind::Function {
        let mut tokens = vec!["private".to_string(), "no-cache".to_string()];
        for t in verb_cache.unwrap_or("").split(',').map(|t| t.trim().to_ascii_lowercase()).filter(|t| !t.is_empty()) {
            if !tokens.contains(&t) {
                tokens.push(t);
            }
        }
        tokens.join(", ")
    } else {
        "no-store".to_string()
    };
    if let Ok(hv) = HeaderValue::from_str(&cache_control) {
        resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, hv);
    }
    if kind == VerbKind::Function {
        let mut vary = "Authorization".to_string();
        for n in state.exec.verb_info(route).and_then(|i| i.http).map(|h| h.request_headers).unwrap_or_default() {
            vary.push_str(", ");
            vary.push_str(&n);
        }
        // A joined value that does not parse falls back to the `Authorization` the response always varied on.
        let hv = HeaderValue::from_str(&vary).unwrap_or_else(|_| HeaderValue::from_static("Authorization"));
        resp.headers_mut().insert(axum::http::header::VARY, hv);
        if status == 200 {
            let header = |name| resp.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            let etag = http_etag(
                &header(CONTENT_TYPE),
                &header(axum::http::header::CONTENT_LANGUAGE),
                disposition.as_deref().unwrap_or(""),
                &body,
            );
            if let Some(pre) = pre {
                match pre.evaluate_read(Some(&etag)) {
                    Ok(()) => {}
                    Err(crate::preconditions::ReadPrecondition::Invalid(m)) => {
                        return problem(StatusCode::BAD_REQUEST, "invalid-input", m, route)
                    }
                    Err(crate::preconditions::ReadPrecondition::Failed) => {
                        return problem(
                            StatusCode::PRECONDITION_FAILED,
                            "precondition-failed",
                            format!("If-Match did not match the output of /act/{route}"),
                            route,
                        )
                    }
                    Err(crate::preconditions::ReadPrecondition::NotModified) => {
                        let mut r = empty_response(StatusCode::NOT_MODIFIED);
                        if let Ok(hv) = HeaderValue::from_str(&etag) {
                            r.headers_mut().insert(ETAG, hv);
                        }
                        for name in [axum::http::header::CACHE_CONTROL, axum::http::header::VARY] {
                            if let Some(v) = resp.headers().get(&name) {
                                r.headers_mut().insert(name, v.clone());
                            }
                        }
                        return r;
                    }
                }
            }
            if let Ok(hv) = HeaderValue::from_str(&etag) {
                resp.headers_mut().insert(ETAG, hv);
            }
        }
    }
    *resp.body_mut() = Body::from(body);
    resp
}

/// What the blocking closure of an HTTP verb's run returns to the request future.
type HttpRun = Result<Result<crate::http_verb::frame::HttpOutcome, Failed>, tokio::task::JoinError>;

/// Run an HTTP verb on the blocking pool under the in-flight slot and the wasm permit, with the
/// idempotency claim (an action under a key) inside the closure beside them: a dropped request leaves it
/// to the execution's outcome (ADR-0161 D21).
#[allow(clippy::too_many_arguments)]
async fn run_http_verb(
    state: &Arc<AppState>,
    route: &str,
    kind: VerbKind,
    entry: crate::http_verb::frame::HttpEntry,
    principal: Principal,
    body: Bytes,
    headers: Vec<(String, String)>,
    delegation: Option<Delegation>,
    // ADR-0187: the request's write scope, if it carried one; it bounds every write of the call tree.
    write_scope: Option<Arc<crate::write_scope::WriteScope>>,
    mut claim: Option<IdemClaim>,
    mut webhook: Option<WebhookRun>,
    // When the request ends; a first-use compile of a stored component stops by it (ADR-0164 D4).
    deadline: Option<std::time::Instant>,
) -> Result<(HttpRun, Arc<crate::request::RequestContext>, ReadSetHeader), Box<Response>> {
    let origins = state.http_verbs.as_ref().map(|c| c.redirect_origins.clone()).unwrap_or_default();
    let reqctx = Arc::new(entry.request_context(headers).with_redirect_origins(origins));
    let reqctx2 = reqctx.clone();
    let requesting_principal = principal.clone();
    let stored_scope = write_scope.clone();
    // A verified delivery holds its owner's webhook-account slot, taken before the claim's cost step.
    let slot = match webhook.as_mut() {
        Some(w) => w.slot.take(),
        None => match state.principal_inflight.try_acquire(state, &principal, route) {
            Ok(slot) => slot,
            Err(r) => return Err(Box::new(refuse_after_claim(claim, r).await)),
        },
    };
    let (st, route2, input) = (state.clone(), route.to_string(), body.to_vec());
    let scheme = webhook.as_ref().map(|w| w.scheme.clone()).unwrap_or_default();
    // Set when the start re-stamp finds the identity no longer ours; the closure then does not run the verb.
    let lost: Arc<std::sync::Mutex<Option<crate::webhook_replay::WebhookStart>>> =
        Arc::new(std::sync::Mutex::new(None));
    let lost2 = lost.clone();
    let actor = actor_of(&delegation);
    let result = run_wasm_blocking(&state.wasm_limiter, move || {
        let _lent = lend_slot(&slot);
        // The guard lives in this closure, so a dropped request leaves the claim to the run's outcome.
        let mut webhook = webhook;
        if let Some(w) = webhook.as_mut() {
            match w.guard.state.shared.webhook_start(&w.guard.id, &w.guard.token) {
                crate::webhook_replay::WebhookStart::Run => {}
                other => {
                    // The verb will not run, so a claim the store may still hold is given back: left pending it
                    // would answer the sender's retry as in flight.
                    if other == crate::webhook_replay::WebhookStart::Unavailable {
                        w.guard.release();
                    } else {
                        w.guard.settled = true;
                    }
                    *lost2.lock_safe() = Some(other);
                    let error = InvokeError::Unavailable("the delivery is no longer ours to run".to_string());
                    return (Err(error), ReadSetHeader::None, slot);
                }
            }
        }
        let res = crate::request::with_request(reqctx2.clone(), || {
            crate::delegation::with_invoke_delegated(actor.is_some(), || {
                crate::delegation::with_invoke_actor(actor, || {
                    crate::write_scope::with_invoke_write_scope(write_scope, || {
                        crate::wasm_exec::with_request_deadline(deadline, || {
                            st.exec.invoke_http(&route2, Some(kind), &principal, input, entry)
                        })
                    })
                })
            })
        });
        if let Some(w) = webhook.as_mut() {
            // Accepted on a commit and on an outcome that may have committed; released on any refusal or error.
            let cfg = st.http_verbs.as_ref().and_then(|c| c.webhooks.as_ref());
            let record = |outcome: DeliveryOutcome, reason: AuditReason| {
                if let Some(cfg) = cfg {
                    crate::http_verb::webhook::verify::record(&cfg.audit, &route2, &w.scheme, outcome, reason, None);
                }
            };
            match &res {
                Ok(o) if o.status < 400 => {
                    record(DeliveryOutcome::Accepted, AuditReason::NoReason);
                    w.guard.accept();
                }
                Err(_) if reqctx2.unknown_outcome() => {
                    record(DeliveryOutcome::Unknown, AuditReason::NoReason);
                    w.guard.accept();
                }
                Err(InvokeError::Quota(_)) => {
                    record(DeliveryOutcome::Refused, AuditReason::Quota);
                    w.guard.release();
                }
                // The verb's own failure, a status of 400 or more, or a host refusal (the pin's `Superseded` 503, a `requires`
                // refusal, `Unavailable`): no draft reason fits, so the outcome stands alone.
                _ => {
                    record(DeliveryOutcome::Released, AuditReason::NoReason);
                    w.guard.release();
                }
            }
        }
        if let Some(claim) = claim.as_mut() {
            match &res {
                // Stored only below 400; a refusal or an error releases the claim.
                Ok(o) if o.status < 400 => {
                    let ct = o.content_type.clone().or_else(|| reqctx2.ran_produces());
                    claim.state.shared.idem_commit(
                        &claim.ck,
                        wrap_scoped(stored_scope.as_deref(), encode_http_replay(o, ct.as_deref())),
                    );
                    claim.disarm();
                }
                Err(_) if reqctx2.unknown_outcome() => {
                    claim
                        .state
                        .shared
                        .idem_commit(&claim.ck, wrap_scoped(stored_scope.as_deref(), vec![ENVELOPE_UNKNOWN]));
                    claim.disarm();
                }
                _ => claim.release_inline(),
            }
        }
        let read_set = match &res {
            Ok(o) => {
                let chosen = o.content_type.clone().or_else(|| reqctx2.ran_produces());
                run_read_set(&st, &reqctx2, chosen, &principal, deadline)
            }
            Err(_) => ReadSetHeader::None,
        };
        (res, read_set, slot)
    })
    .await;
    let (result, read_set) = match result {
        Ok((Ok(outcome), read_set, _)) => (Ok(Ok(outcome)), read_set),
        Ok((Err(error), _, slot)) => {
            let failed = Failed::tested(state, &requesting_principal, delegation, slot, error).await;
            (Ok(Err(failed)), ReadSetHeader::None)
        }
        Err(join) => (Err(join), ReadSetHeader::None),
    };
    #[cfg(test)]
    crate::tests::http_tests::after_run_seam(route);
    let lost = lost.lock_safe().take();
    let lost_record = |reason: AuditReason| {
        if let Some(cfg) = state.http_verbs.as_ref().and_then(|c| c.webhooks.as_ref()) {
            crate::http_verb::webhook::verify::record(
                &cfg.audit,
                route,
                &scheme,
                DeliveryOutcome::Refused,
                reason,
                None,
            );
        }
    };
    match lost {
        Some(crate::webhook_replay::WebhookStart::Accepted) => {
            lost_record(AuditReason::Replay);
            return Err(Box::new(accepted_replay_response()));
        }
        Some(crate::webhook_replay::WebhookStart::InFlight) => {
            lost_record(AuditReason::InFlight);
            return Err(Box::new(in_flight_response(route)));
        }
        Some(crate::webhook_replay::WebhookStart::Unavailable) => {
            let refused = crate::http_verb::webhook::verify::guard_unavailable();
            lost_record(refused.reason);
            return Err(Box::new(refusal_response(route, &refused)));
        }
        Some(crate::webhook_replay::WebhookStart::Run) | None => {}
    }
    Ok((result, reqctx, read_set))
}

/// Answer a finished HTTP verb run: its own response, or the problem its error maps to.
fn http_run_response(
    state: &Arc<AppState>,
    route: &str,
    kind: VerbKind,
    run: HttpRun,
    reqctx: &crate::request::RequestContext,
    read_set: ReadSetHeader,
    pre: Option<&Preconditions>,
) -> Response {
    match run {
        Ok(Ok(o)) => {
            let chosen = o.content_type.clone().or_else(|| reqctx.ran_produces());
            let resp = http_verb_response(state, kind, o.status, &o.headers, chosen, o.body, read_set, pre, route);
            measured_response(reqctx, resp)
        }
        Ok(Err(failed)) => failed.into_problem(route),
        Err(join) => {
            tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, route = %crate::egress::escape_field(route), "execution task failed: {join}");
            problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the execution task failed".to_string(), route)
        }
    }
}

/// `GET` of a deployed HTTP function (ADR-0161 D14), or an accessor dispatched to by a data-plane request (D15).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn invoke_http_function(
    state: &Arc<AppState>,
    route: &str,
    entry: crate::http_verb::frame::HttpEntry,
    principal: Principal,
    body: Bytes,
    pre: Preconditions,
    headers: Vec<(String, String)>,
    delegation: Option<Delegation>,
    // ADR-0187: the request's write scope, if it carried one; it bounds every write of the call tree.
    write_scope: Option<Arc<crate::write_scope::WriteScope>>,
    // When the request ends; a first-use compile of a stored component stops by it (ADR-0164 D4).
    deadline: Option<std::time::Instant>,
) -> Response {
    match run_http_verb(
        state,
        route,
        VerbKind::Function,
        entry,
        principal,
        body,
        headers,
        delegation,
        write_scope,
        None,
        None,
        deadline,
    )
    .await
    {
        Ok((run, reqctx, read_set)) => {
            http_run_response(state, route, VerbKind::Function, run, &reqctx, read_set, Some(&pre))
        }
        Err(resp) => *resp,
    }
}

/// `POST` of a deployed HTTP action (ADR-0161 D14, D21): the verb's own response whatever `Prefer`
/// says, with the `Idempotency-Key` claim settled by the execution's outcome. An anonymous caller's key
/// is ignored, as on any action.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn invoke_http_action(
    state: &Arc<AppState>,
    route: &str,
    entry: crate::http_verb::frame::HttpEntry,
    principal: Principal,
    idem: Option<String>,
    body: Bytes,
    headers: Vec<(String, String)>,
    delegation: Option<Delegation>,
    // ADR-0187: the request's write scope, if it carried one; it bounds every write of the call tree.
    write_scope: Option<Arc<crate::write_scope::WriteScope>>,
    // When the request ends; a first-use compile of a stored component stops by it (ADR-0164 D4).
    deadline: Option<std::time::Instant>,
) -> Response {
    let (mut entry, mut principal, mut idem, mut delegation) = (entry, principal, idem, delegation);
    let mut webhook = None;
    let gate = match verify_gate(state, route) {
        Ok(gate) => gate,
        Err(e) => return invoke_error_to_problem(route, e),
    };
    if let Some((decl, owner)) = gate {
        match webhook_pipeline(state, route, &decl, &owner, &entry, &principal, &body).await {
            Ok(run) => {
                // The delivery runs as the anonymous sender (D19): no actor, no sub-token scope and no
                // idempotency entry; the replay guard is its only record.
                entry = entry.with_account(run.account.clone()).with_verified();
                if state.site_checks.is_some() {
                    entry = entry.with_sender(principal.clone());
                }
                principal = Principal::anonymous();
                (idem, delegation) = (None, None);
                webhook = Some(run);
            }
            Err(resp) => return *resp,
        }
    }
    let claim = match idem.filter(|_| !principal.is_anonymous()) {
        Some(key) => match idem_gate(
            state,
            route,
            &principal,
            &key,
            true,
            entry.raw_query().and_then(|q| QueryCheck::of(VerbKind::Action, q)),
        )
        .await
        {
            Ok(c) => Some(c),
            Err(resp) => return *resp,
        },
        None => None,
    };
    match run_http_verb(
        state,
        route,
        VerbKind::Action,
        entry,
        principal,
        body,
        headers,
        delegation,
        write_scope,
        claim,
        webhook,
        deadline,
    )
    .await
    {
        Ok((run, reqctx, read_set)) => http_run_response(state, route, VerbKind::Action, run, &reqctx, read_set, None),
        Err(resp) => *resp,
    }
}

/// RAII claim on a webhook delivery's replay identity (ADR-0161 D21). It is owned by the request
/// future until the blocking run starts, so a request dropped before then releases the claim; once the
/// run owns it, only the run's outcome settles it.
struct ReplayGuard {
    state: Arc<AppState>,
    id: crate::webhook_replay::ReplayId,
    token: crate::webhook_replay::HolderToken,
    settled: bool,
}

impl ReplayGuard {
    fn accept(&mut self) {
        self.settled = true;
        self.state.shared.webhook_accept(&self.id, &self.token);
    }
    /// Release from inside the run's blocking closure: a direct call.
    fn release(&mut self) {
        self.settled = true;
        self.state.shared.webhook_release(&self.id, &self.token);
    }

    /// Release from async code and wait for it, as [`IdemClaim::release`] does.
    async fn release_awaited(mut self) {
        if std::mem::replace(&mut self.settled, true) {
            return;
        }
        let (state, id, token) = (self.state.clone(), self.id, self.token.clone());
        let task = tokio::spawn(release_hop(state, move |s| {
            s.shared.webhook_release(&id, &token);
        }));
        let _ = task.await;
    }
}

impl Drop for ReplayGuard {
    fn drop(&mut self) {
        if std::mem::replace(&mut self.settled, true) {
            return;
        }
        let (id, token) = (self.id, self.token.clone());
        release_detached(self.state.clone(), move |s| {
            s.shared.webhook_release(&id, &token);
        });
    }
}

/// A delivery that passed steps 1 to 8: its claim and its owner's account slot.
struct WebhookRun {
    guard: ReplayGuard,
    /// The scheme's name, for the audit line and the counter.
    scheme: String,
    slot: Option<crate::principal_inflight::Slot>,
    account: crate::http_verb::webhook::account::CostAccount,
}

/// The `verify` declaration and owner of the verb `route` resolves to, when the host verifies deliveries. `Err`
/// where a look-up found no verb and does not count.
pub(crate) fn verify_gate(
    state: &AppState,
    route: &str,
) -> Result<Option<(crate::http_verb::VerifyDecl, String)>, InvokeError> {
    if state.http_verbs.as_ref().is_none_or(|c| c.webhooks.is_none()) {
        return Ok(None);
    }
    let note = lookup_note(state);
    let missed = || miss_refusal(state, note).map_or(Ok(None), Err);
    let Some(info) = state.exec.verb_info(route) else { return missed() };
    let Some(decl) = info.http.and_then(|h| h.verify) else { return Ok(None) };
    match state.exec.verb_policy(route) {
        Some(policy) => Ok(Some((decl, policy.owner))),
        None => missed(),
    }
}

fn refusal_response(route: &str, r: &crate::http_verb::webhook::verify::Refused) -> Response {
    let mut resp = problem(r.status, r.code, r.detail.clone(), route);
    if r.retry_after {
        resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    resp
}

/// An accepted delivery seen again: nothing runs and nothing is returned but the mark.
fn accepted_replay_response() -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert("restact-webhook-replay", HeaderValue::from_static("1"));
    resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn in_flight_response(route: &str) -> Response {
    request_in_flight_problem("this delivery is already being processed".to_string(), route)
}

/// Steps 1 to 8 of the draft's "Verifying a delivery" (ADR-0161 D17), in order. `Err` is the answer.
async fn webhook_pipeline(
    state: &Arc<AppState>,
    route: &str,
    decl: &crate::http_verb::VerifyDecl,
    owner: &str,
    entry: &crate::http_verb::frame::HttpEntry,
    principal: &Principal,
    body: &Bytes,
) -> Result<WebhookRun, Box<Response>> {
    use crate::http_verb::webhook::verify as v;
    use crate::webhook_replay::WebhookClaim;
    let cfg = state.http_verbs.as_ref().and_then(|c| c.webhooks.as_ref());
    // One place records every refusal: the counter, and the audit line unless the limiter withholds it.
    let audit = |reason: AuditReason, scope: Option<&str>| {
        if let Some(cfg) = cfg {
            v::record(&cfg.audit, route, &decl.scheme, DeliveryOutcome::Refused, reason, scope);
        }
    };
    let refuse = |r: v::Refused| {
        audit(r.reason, r.scope);
        Box::new(refusal_response(route, &r))
    };
    let cache = state.webhook_keys.as_deref().filter(|_| state.secret_lookup.is_none());
    let Some(cfg) = cfg.filter(|_| cache.is_some() || state.secret_lookup.is_some()) else {
        return Err(refuse(v::unavailable(AuditReason::SecretUnavailable)));
    };
    v::check_size(body.len(), cfg.max_body_bytes).map_err(refuse)?;
    let note = lookup_note(state);
    let defining = state.exec.resolve_defining_route(route);
    // Not the sender's fault, so it is no recorded refusal.
    if let Some(resp) = defining.is_none().then(|| miss_response(state, note, route)).flatten() {
        return Err(Box::new(resp));
    }
    v::check_route(route, defining.as_deref()).map_err(refuse)?;
    // The reads before the signature check share one read permit, inside the anonymous share, so junk-signature
    // posts cannot starve authenticated readers; a full limiter refuses here, before either read (ADR-0175).
    let read_permit = state.acquire_read(principal, route).await.map_err(Box::new)?;
    // Step 3: the real caller's execute check; the verb then runs as anonymous. It reads the store before the
    // signature check, so it runs off the reactor, with each `readers:` path walked once per delivery (ADR-0108 D7).
    let allowed = {
        let (state, route, principal) = (state.clone(), route.to_string(), principal.clone());
        run_blocking_read_keeping(read_permit, move || {
            let exec_readers = crate::executors::ExecutorReaders(state.exec.as_ref());
            let readers_resolver = crate::discovery::RequestReaders::new(&exec_readers);
            state.exec.verb_policy(&route).map_or(crate::policy::Decision::Admits, |p| {
                p.allows(crate::policy::Action::Execute, &principal, &readers_resolver)
            })
        })
        .await
    };
    let (allowed, read_permit) = match allowed {
        Ok(r) => r,
        Err(j) => {
            // The panic text can carry internal detail, so the client gets a fixed one.
            tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, route = %crate::egress::escape_field(route), "execute check failed: {j}");
            return Err(Box::new(problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "the execute check could not be completed".to_string(),
                route,
            )));
        }
    };
    let refusal = match allowed {
        crate::policy::Decision::Admits => None,
        crate::policy::Decision::Unknown => Some(crate::wasm_exec::undecided_error()),
        crate::policy::Decision::Refuses if principal.is_anonymous() => Some(InvokeError::Unauthorized),
        crate::policy::Decision::Refuses => Some(InvokeError::Forbidden(format!("may not execute '{route}'"))),
    };
    if let Some(e) = refusal {
        return Err(Box::new(invoke_error_to_problem(route, e)));
    }
    let scheme = crate::http_verb::webhook::schemes::Scheme::from_name(&decl.scheme)
        .ok_or_else(|| refuse(v::unavailable(AuditReason::NotBound)))?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let parsed = Arc::new(v::parse_fields(scheme, entry.raw_headers(), now).map_err(refuse)?);
    let tag = v::owner_tag(owner);
    v::check_accepted_by(decl, owner).map_err(refuse)?;
    // Both forms block, so they run off the reactor (ADR-0100 D4 carries the span across).
    let (decl2, route2, owner2) = (decl.clone(), route.to_string(), owner.to_string());
    let key = if let Some(lookup) = state.secret_lookup.clone() {
        // An embedder's lookup may wait on another service, so it holds its own permit and not a store read's.
        drop(read_permit);
        let permit = cfg.lookups.acquire(tag).await;
        let asked = hop_holding(permit, move || v::ask_key(lookup.as_ref(), &decl2, &route2, &owner2, scheme)).await;
        asked.map_err(|_| refuse(v::unavailable(AuditReason::SecretUnavailable)))?.map_err(refuse)?
    } else {
        let state2 = state.clone();
        let checked = run_blocking_read(read_permit, move || {
            let read = |name: &str, who: &Principal| state2.exec.secrets().secret_for_use(name, who);
            v::check_reference(&state2.secret_source(&read), &decl2, &route2, &owner2)
        })
        .await;
        let id = checked.map_err(|_| refuse(v::unavailable(AuditReason::SecretUnavailable)))?.map_err(refuse)?;
        let Some(cache) = cache else { return Err(refuse(v::unavailable(AuditReason::SecretUnavailable))) };
        v::resolve_key(cache, tag, &id, scheme).await.map_err(refuse)?
    };
    let mac = v::check_signature(&cfg.mac, tag, &parsed, body, key).await.map_err(refuse)?;
    // A query the verb does not declare (a verify-gated verb declares none) is refused here, after the signature
    // and before the replay identity is claimed, so a re-sent delivery with an added parameter is refused, not
    // acknowledged as a replay.
    if let Some(q) = entry.raw_query().filter(|q| !q.is_trivial_for(VerbKind::Action)) {
        let (st, route2, principal2, q2) = (state.clone(), route.to_string(), principal.clone(), q.clone());
        let account = crate::http_verb::webhook::account::CostAccount::webhook(owner);
        let refused =
            run_store_blocking(move || st.exec.query_refusal(&route2, VerbKind::Action, &principal2, &account, &q2))
                .await;
        match refused {
            Ok(Some(e)) => {
                audit(AuditReason::NoReason, None);
                return Err(Box::new(invoke_error_to_problem(route, e)));
            }
            Ok(None) => {}
            Err(j) => {
                tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, route = %crate::egress::escape_field(route), "query check failed: {j}");
                return Err(refuse(v::unavailable(AuditReason::SecretUnavailable)));
            }
        }
    }
    // Step 7: the identity is the verb's defining route, never the request's spelling.
    let id = v::replay_identity(defining.as_deref().unwrap_or(route), &decl.secret, &mac);
    // On PostgreSQL the claim is a round trip, so it runs in a blocking hop holding a claim-limiter permit under
    // the owner's account share. The guard is built in the hop, so a request dropped during it still releases
    // the claim (ADR-0161 D21, ADR-0183).
    let account = crate::http_verb::webhook::account::CostAccount::webhook(owner);
    let ticket = state.claim_limiter.admit_account(&account).await.map_err(|r| {
        let share = r == crate::claim_limiter::Refusal::Share;
        audit(if share { AuditReason::Quota } else { AuditReason::GuardFull }, None);
        Box::new(refusal_response(route, &v::claim_not_admitted(share)))
    })?;
    let claimed = {
        let (state, retention) = (state.clone(), v::retention(&parsed));
        hop_holding(ticket, move || match state.shared.webhook_claim(&id, &tag, retention) {
            WebhookClaim::Claimed(token) => Ok(ReplayGuard { state, id, token, settled: false }),
            other => Err(other),
        })
        .await
    };
    let claimed = claimed.map_err(|join| {
        // A panic answers as a failed check, like the reference hop above, not as claim capacity.
        tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, route = %crate::egress::escape_field(route), "webhook claim task failed: {join}");
        refuse(v::unavailable(AuditReason::SecretUnavailable))
    })?;
    let guard = match claimed {
        Ok(g) => g,
        Err(WebhookClaim::Accepted) => {
            audit(AuditReason::Replay, None);
            return Err(Box::new(accepted_replay_response()));
        }
        Err(WebhookClaim::InFlight) => {
            audit(AuditReason::InFlight, None);
            return Err(Box::new(in_flight_response(route)));
        }
        Err(WebhookClaim::Full(scope)) => return Err(refuse(v::guard_full(scope))),
        Err(WebhookClaim::Unavailable) => return Err(refuse(v::guard_unavailable())),
        Err(WebhookClaim::Claimed(_)) => return Err(refuse(v::unavailable(AuditReason::SecretUnavailable))),
    };
    // Step 8: the owner's webhook account; a refusal releases the claim and waits for it.
    let slot = match state.principal_inflight.try_slot_account(&account) {
        Ok(slot) => slot,
        Err(()) => {
            audit(AuditReason::Quota, None);
            guard.release_awaited().await;
            return Err(Box::new(problem(
                StatusCode::TOO_MANY_REQUESTS,
                "quota",
                "the owner's webhook account has too many deliveries in flight".to_string(),
                route,
            )));
        }
    };
    Ok(WebhookRun { guard, scheme: decl.scheme.clone(), slot, account })
}

/// What an asynchronous start's one starting hop needs: the quota check, the per-principal wasm slot, the
/// operation create, the continuation's spawn and the key's commit (ADR-0183 D6).
struct AsyncStart {
    state: Arc<AppState>,
    route: String,
    principal: Principal,
    actor: Option<String>,
    /// ADR-0187: the scope the start was made under; the continuation runs under it and a replay of the start names it.
    write_scope: Option<Arc<crate::write_scope::WriteScope>>,
    input: Vec<u8>,
    /// The request's decoded query, admitted before an operation exists.
    query: Arc<ParsedQuery>,
    claim: Option<IdemClaim>,
    /// ADR-0165 D4: the input stays charged to the body budget until the operation ends.
    charge: Option<Arc<crate::body_budget::Charge>>,
    /// The request's runtime, so the hop spawns the continuation itself.
    rt: tokio::runtime::Handle,
}

impl AsyncStart {
    /// Runs on the blocking pool holding a limiter permit. Once the create returns, the continuation is
    /// spawned and the key committed in this same closure, so a request dropped mid-hop strands neither the
    /// operation nor the key. A refusal after a keyed claim releases it directly before the answer (D5).
    fn register(self) -> Response {
        let Self { state, route, principal, actor, write_scope, input, query, mut claim, charge, rt } = self;
        let refuse = |claim: &mut Option<IdemClaim>, resp: Response| {
            if let Some(c) = claim.as_mut() {
                c.release_inline();
            }
            resp
        };
        // Counted before the operation exists, so the stop knows of every one that is answered `202` (ADR-0166).
        let Some(accepted) = state.accepted_ops.accept() else {
            return refuse(&mut claim, crate::http_util::draining_problem());
        };
        // Quota pre-check (mirrors the data-plane write path): refuse to register an operation a tenant has
        // no budget to run, rather than accepting it and only surfacing the refusal on poll. The actual fuel
        // is debited by the executor.
        if let Some(hit) = state.exec.quota_exceeded(principal.label()) {
            return refuse(&mut claim, invoke_error_to_problem(&route, InvokeError::Quota(hit)));
        }
        // A refusal here is synchronous: no operation exists and no 202 is sent.
        let account = CostAccount::principal(principal.label());
        let note = (!query.is_trivial_for(VerbKind::Action)).then(|| lookup_note(&state));
        if let Some(e) = state.exec.query_refusal(&route, VerbKind::Action, &principal, &account, &query) {
            return refuse(&mut claim, invoke_error_to_problem(&route, e));
        }
        // The check does nothing where it finds no verb, so the start goes on only if such a miss counts.
        if let Some(resp) = note.and_then(|n| miss_response(&state, n, &route)) {
            return refuse(&mut claim, resp);
        }
        let slot = match state.principal_inflight.try_acquire(&state, &principal, &route) {
            Ok(s) => s,
            Err(r) => return refuse(&mut claim, r),
        };
        // Register the operation behind the `SharedState` seam: id generation (an unguessable counter+suffix
        // id), the evict-only-settled bound, and the saturation refusal (503 once the table is
        // full of in-flight ops, keeping it bounded — the client retries) all live in the impl.
        let id = match state.shared.op_create(principal.label()) {
            OpCreate::Created(id) => id,
            OpCreate::Saturated => {
                let resp = problem(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "too many in-flight asynchronous operations; retry later".to_string(),
                    &route,
                );
                return refuse(&mut claim, resp);
            }
        };
        // The continuation gets its OWN root trace, linked (never parented) to the kickoff's context: a
        // `tracing` registry closes a parent only after its children close, so a continuation under the
        // kickoff's span would hold its `http.server` open for the whole run.
        // Built here, so a refused start exports no root trace; the hop carries the kickoff's span, so this
        // links to it.
        use tracing::Instrument as _;
        let root = crate::telemetry::new_async_root_linked_to_kickoff();
        let status_url = format!("/operations/{id}");
        // One serialization feeds the response and the stored record, so a replay is identical.
        let body = serde_json::to_vec(&operation_json(&id, &OperationView::default())).unwrap_or_default();
        let (committing, committed) = tokio::sync::oneshot::channel();
        let stored = claim.as_ref().map(|c| StoredStart {
            ck: c.ck.clone(),
            result: wrap_scoped(write_scope.as_deref(), encode_async_replay(&status_url, &body)),
            committed,
        });
        let result = stored.as_ref().map(|s| s.result.clone());
        rt.spawn(
            continue_operation(state, id, route, principal, actor, write_scope, input, slot, charge, accepted, stored)
                .instrument(root),
        );
        let mut resp = Response::new(Body::from(body));
        *resp.status_mut() = StatusCode::ACCEPTED;
        resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Ok(v) = HeaderValue::from_str(&status_url) {
            resp.headers_mut().insert(LOCATION, v);
        }
        if let Some((mut c, result)) = claim.take().zip(result) {
            c.state.shared.idem_commit(&c.ck, result);
            c.disarm();
        }
        drop(committing);
        resp
    }
}

/// The key and stored `202` of a keyed asynchronous start, so an operation that never runs can take them back.
struct StoredStart {
    ck: String,
    result: Vec<u8>,
    /// Closes once the start has committed the key.
    committed: tokio::sync::oneshot::Receiver<()>,
}

/// Settle an operation the stop came before (ADR-0166): its key is new again and it ends as failed. Blocks.
fn settle_unstarted(st: &AppState, id: &str, route: &str, stored: Option<StoredStart>) {
    if let Some(s) = stored {
        let _ = s.committed.blocking_recv();
        st.shared.idem_forget(&s.ck, &s.result);
    }
    let problem = problem_value(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "the server stopped before this operation started, and nothing ran; send the request again".to_string(),
        route,
    );
    st.shared.op_settle(id, Err(OpError { problem, failure: None }));
}

/// The operation's run. The outcome is mapped and settled on the run's blocking thread; where it arrives
/// otherwise (a panicked closure) the settle is a finishing hop, so the operation always settles.
#[allow(clippy::too_many_arguments)]
async fn continue_operation(
    st: Arc<AppState>,
    id: String,
    route: String,
    principal: Principal,
    actor: Option<String>,
    write_scope: Option<Arc<crate::write_scope::WriteScope>>,
    input: Vec<u8>,
    slot: Option<crate::principal_inflight::Slot>,
    charge: Option<Arc<crate::body_budget::Charge>>,
    accepted: crate::accepted_ops::Accepted,
    stored: Option<StoredStart>,
) {
    let _charge = charge;
    // Held here to the end as well, so the stop also waits for the settle after a panic.
    let accepted = Arc::new(accepted);
    let permit = tokio::select! {
        biased;
        () = accepted.closed() => None,
        p = acquire_wasm_permit(&st.wasm_limiter, None) => Some(p.unwrap_or(InflightPermit::new(None))),
    };
    let Some(permit) = permit else {
        let hop = st.claim_limiter.finish().await;
        let r = route.clone();
        if let Err(join) = hop_holding(hop, move || settle_unstarted(&st, &id, &r, stored)).await {
            tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, route = %crate::egress::escape_field(&route), "settling an operation that did not start failed: {join}");
        }
        return;
    };
    let running = accepted.clone();
    let (st_inner, r, id2) = (st.clone(), route.clone(), id.clone());
    let result = run_with_permit(permit, move || {
        if !running.start() {
            return settle_unstarted(&st_inner, &id2, &r, stored);
        }
        let _lent = lend_slot(&slot);
        let _slot = slot;
        // The actor is captured at start and moves into the continuation (D6 a): the operation completes
        // under the bounds it started with and carries the same actor, whatever the grant does later.
        // The scope is captured at start as well (ADR-0187): a write inside the operation is bounded as it would have been
        // in the request that started it, however long the operation runs.
        let res = crate::delegation::with_invoke_delegated(actor.is_some(), || {
            crate::delegation::with_invoke_actor(actor, || {
                crate::write_scope::with_invoke_write_scope(write_scope, || {
                    st_inner.exec.invoke(&r, Some(VerbKind::Action), &principal, input)
                })
            })
        });
        let outcome = match res {
            Ok(bytes) => Ok(bytes),
            Err(e) => {
                // Kept beside the problem, never in it: each read tests who may see it (ADR-0214).
                let failure = match &e {
                    InvokeError::VerbFailed(f) => Some(Box::new((**f).clone().without_log_text())),
                    _ => None,
                };
                let (s, c, d) = invoke_error_parts(e);
                // The recorded error is persisted (jsonb on PostgreSQL, which cannot hold U+0000) and
                // the caller already has its 202, so it cannot be refused: replace.
                let problem = problem_value(s, &c.replace('\0', "\u{FFFD}"), d.replace('\0', "\u{FFFD}"), &r);
                Err(OpError { problem, failure })
            }
        };
        // A no-op if the op was cancelled while running (the result is discarded) or already evicted: the
        // `SharedState` impl enforces both.
        st_inner.shared.op_settle(&id2, outcome);
    })
    .await;
    if let Err(join) = result {
        // The panic text can carry store detail, and the operation record is readable by the caller.
        tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, route = %crate::egress::escape_field(&route), "asynchronous operation task failed: {join}");
        let problem = problem_value(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "the execution task failed".to_string(),
            &route,
        );
        let outcome = Err(OpError { problem, failure: None });
        let permit = st.claim_limiter.finish().await;
        let _ = hop_holding(permit, move || st.shared.op_settle(&id, outcome)).await;
    }
}

/// Start an asynchronous action (F-4, AIP-151): register an operation, run the
/// verb in the background, and respond 202 + Location + the accepted body.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_async(
    state: &Arc<AppState>,
    route: &str,
    principal: Principal,
    body: Bytes,
    // ADR-0109: the request's delegation; its actor stamps the operation's writes (D6 a).
    delegation: Option<Delegation>,
    // ADR-0187: the request's write scope; the operation keeps it for its whole run.
    write_scope: Option<Arc<crate::write_scope::WriteScope>>,
    idem: Option<String>,
    query: Arc<ParsedQuery>,
) -> Response {
    // The share slot and one deadline cover every starting hop; the slot drops when they return, before the
    // run (ADR-0183 D3, D7).
    let adm = match state.claim_limiter.begin(state, &principal).await {
        Ok(a) => a,
        Err(r) => return r.response(route),
    };
    // The key is claimed before anything is registered, and the guard releases it on every refusal
    // below, so a retry after a quota or saturation refusal is not stuck behind a pending claim.
    let (claim, adm) = match idem.filter(|_| !principal.is_anonymous()) {
        Some(key) => {
            match idem_gate_in(state, route, &principal, adm, &key, false, QueryCheck::of(VerbKind::Action, &query))
                .await
            {
                Ok((c, adm)) => (Some(c), adm),
                Err(resp) => return *resp,
            }
        }
        None => (None, adm),
    };
    // A refusal here is after the claim, so the claim is released and awaited before the answer.
    let permit = match adm.permit().await {
        Ok(p) => p,
        Err(r) => {
            // The slot is for the starting hops, so it goes before the release wait, which can be long on a full node.
            drop(adm);
            return refuse_after_claim(claim, r.response(route)).await;
        }
    };
    let start = AsyncStart {
        state: state.clone(),
        route: route.to_string(),
        principal,
        actor: actor_of(&delegation),
        write_scope,
        input: body.to_vec(),
        query,
        claim,
        charge: crate::body_budget::current_charge(),
        rt: tokio::runtime::Handle::current(),
    };
    // The admission rides through the hop so a dropped request leaves its slot with the running hop.
    match hop_holding(permit, move || (start.register(), adm)).await {
        Ok((resp, _adm)) => resp,
        Err(join) => {
            // The claim's guard went down with the closure and released itself.
            tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, route = %crate::egress::escape_field(route), "asynchronous start task failed: {join}");
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "the asynchronous start could not be completed".to_string(),
                route,
            )
        }
    }
}

pub(crate) fn operation_json(id: &str, op: &OperationView) -> serde_json::Value {
    let mut v = serde_json::json!({ "name": format!("operations/{id}"), "done": op.done });
    if let Some(bytes) = &op.result {
        v["result"] = serde_json::json!(String::from_utf8_lossy(bytes));
    }
    if let Some(err) = &op.error {
        v["error"] = err.clone();
    }
    v
}

/// List the caller's asynchronous operations (ADR-0049): owner-scoped (the
/// `/operations/{id}` rule — other tenants' work is invisible, not 403),
/// oldest-first. No pagination: the store bounds the operations it keeps
/// (`MAX_OPERATIONS` in flight; in process the oldest settled operation of the
/// owner holding the most is evicted, on PostgreSQL the oldest of the same owner), so a response
/// without a page token is the complete list (the ADR records why AIP-158 is
/// deliberately omitted). A store failure answers `503` `unavailable`, never an
/// empty list.
pub(crate) async fn list_operations(state: State<Arc<AppState>>, headers: HeaderMap) -> Response {
    use tracing::Instrument as _;
    let auth_span = crate::telemetry::facade::auth_span();
    list_operations_inner(state, headers).instrument(auth_span).await
}

async fn list_operations_inner(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let (principal, deleg) = match authenticate_request(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // ADR-0092 D4: async operations have no per-object prefix to confine a
    // sub-token to — refused outright (see `sub_tokens`'s module doc).
    if let Some(resp) = crate::sub_tokens::deny_unscoped(&principal, "/operations") {
        return resp;
    }
    // Anonymous callers share one label, so under configured auth they own no
    // operations: nothing to list, and the store is not consulted.
    if state.is_anonymous_under_auth(&principal) {
        return json_response(StatusCode::OK, serde_json::json!({ "operations": [] }));
    }
    let listed = match state.shared.op_list(principal.label()) {
        Ok(l) => l,
        Err(_) => {
            return problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "operation store unavailable; retry later".to_string(),
                "/operations",
            )
        }
    };
    match operations_as_read(&state, &principal, deleg, listed, "/operations").await {
        Ok((mine, member)) => operations_response(serde_json::json!({ "operations": mine }), member),
        Err(refusal) => refusal,
    }
}

/// Each operation as this reader sees it, and whether any of them carries a `restact_failure` member. A stored
/// failure is tested now, on the verb that failed, with the reading credential; `Err` is the answer when that needs
/// a read permit and none is free (ADR-0214).
async fn operations_as_read(
    state: &Arc<AppState>,
    principal: &Principal,
    delegation: Option<Delegation>,
    operations: Vec<(String, OperationView)>,
    instance: &str,
) -> Result<(Vec<serde_json::Value>, bool), Response> {
    let mut read: Vec<serde_json::Value> = operations.iter().map(|(id, op)| operation_json(id, op)).collect();
    // A read-only or path-scoped credential is refused whatever the verb, so it takes no permit.
    if crate::delegation::deny_change(&delegation, &axum::http::Method::PUT, instance).is_some() {
        return Ok((read, false));
    }
    let untested: Vec<(usize, Box<Failure>, serde_json::Value)> = operations
        .into_iter()
        .enumerate()
        .filter_map(|(at, (_, op))| {
            let failure = op.failure.filter(|f| lender_admits(principal, f))?;
            let member = failure.member()?;
            Some((at, failure, member))
        })
        .collect();
    if untested.is_empty() {
        return Ok((read, false));
    }
    let permit = state.acquire_read(principal, instance).await?;
    let (st, principal) = (state.clone(), principal.clone());
    let admitted = run_blocking_read(permit, move || {
        // Operations that failed in the same code on the same authority are tested once, and one route's
        // definitions are re-read once however many of its versions are listed.
        let mut answers: std::collections::HashMap<(String, String, bool), bool> = Default::default();
        let mut refreshed = Default::default();
        let mut admitted = untested;
        admitted.retain(|(_, failure, _)| {
            let (route, code_sha, lent) = failure.placed();
            *answers.entry((route.to_string(), code_sha.to_string(), lent)).or_insert_with(|| {
                may_replace_code_in(&st, &principal, &delegation, route, code_sha, lent, &mut refreshed)
            })
        });
        admitted
    })
    .await;
    let admitted = admitted.map_err(|join| {
        tracing::error!(target: crate::telemetry::facade::TARGET_INVOKE, "operation read task failed: {join}");
        problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the operation read failed".to_string(), instance)
    })?;
    let mut any = false;
    for (at, _, member) in admitted {
        // A stored error that is not an object was not written by the host, so it takes no member.
        if let Some(error) = read.get_mut(at).and_then(|op| op.get_mut("error")?.as_object_mut()) {
            error.insert("restact_failure".into(), member);
            any = true;
        }
    }
    Ok((read, any))
}

/// A read of operations. One that carries a member is for this caller alone, so no cache keeps it.
fn operations_response(body: serde_json::Value, member: bool) -> Response {
    let mut resp = json_response(StatusCode::OK, body);
    if member {
        resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    resp
}

/// One operation as this reader sees it.
async fn operation_response(
    state: &Arc<AppState>,
    principal: &Principal,
    delegation: Option<Delegation>,
    id: &str,
    op: OperationView,
) -> Response {
    match operations_as_read(state, principal, delegation, vec![(id.to_string(), op)], id).await {
        Ok((mut read, member)) => operations_response(read.pop().unwrap_or_default(), member),
        Err(refusal) => refusal,
    }
}

/// Poll an asynchronous operation (AIP-151). Owner-scoped: a caller that is not
/// the operation's owner is told it does not exist (404), so the sequential `op-N`
/// id is not a handle onto another tenant's work.
pub(crate) async fn get_operation(state: State<Arc<AppState>>, headers: HeaderMap, id: ItemId) -> Response {
    use tracing::Instrument as _;
    let auth_span = crate::telemetry::facade::auth_span();
    get_operation_inner(state, headers, id).instrument(auth_span).await
}

async fn get_operation_inner(State(state): State<Arc<AppState>>, headers: HeaderMap, ItemId(id): ItemId) -> Response {
    let (principal, deleg) = match authenticate_request(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    read_operation(&state, &principal, deleg, &id).await
}

/// The answer of `GET /operations/{id}` to an authenticated principal; the `/mcp` facet's
/// `get_operation` reads through it too.
pub(crate) async fn read_operation(
    state: &Arc<AppState>,
    principal: &Principal,
    delegation: Option<Delegation>,
    id: &str,
) -> Response {
    // ADR-0092 D4: async operations have no per-object prefix to confine a
    // sub-token to — refused outright (see `sub_tokens`'s module doc).
    if let Some(resp) = crate::sub_tokens::deny_unscoped(principal, id) {
        return resp;
    }
    let not_found = || problem(StatusCode::NOT_FOUND, "not-found", format!("no operation '{id}'"), id);
    if state.is_anonymous_under_auth(principal) {
        return not_found();
    }
    match state.shared.op_get(id, principal.label()) {
        Some(op) => operation_response(state, principal, delegation, id, op).await,
        None => not_found(),
    }
}

/// Request cancellation of an asynchronous operation (best-effort). Owner-scoped,
/// like `get_operation`: only the operation's owner may cancel it.
pub(crate) async fn cancel_operation(state: State<Arc<AppState>>, headers: HeaderMap, id: ItemId) -> Response {
    use tracing::Instrument as _;
    let auth_span = crate::telemetry::facade::auth_span();
    cancel_operation_inner(state, headers, id).instrument(auth_span).await
}

async fn cancel_operation_inner(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    ItemId(id): ItemId,
) -> Response {
    let (principal, deleg) = match authenticate_request(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // ADR-0092 D4: async operations have no per-object prefix to confine a
    // sub-token to — refused outright (see `sub_tokens`'s module doc).
    if let Some(resp) = crate::sub_tokens::deny_unscoped(&principal, &id) {
        return resp;
    }
    // Anonymous callers own no operations under configured auth: the M3 401,
    // before the store is consulted.
    if let Some(resp) = crate::deny_anonymous_mutation(&state, &principal, &axum::http::Method::DELETE) {
        return resp;
    }
    // ADR-0109 D5: cancelling an operation is a change, refused to a read-only
    // grant before the operation's existence is consulted. Listing and polling
    // are reads.
    if let Some(resp) = crate::delegation::deny_change(&deleg, &axum::http::Method::DELETE, &id) {
        return resp;
    }
    // Only an operation that had already failed holds a failure, and this call changed nothing about it, so a
    // refusal for want of a read permit leaves nothing half done.
    match state.shared.op_cancel(&id, principal.label()) {
        Some(op) => operation_response(&state, &principal, deleg, &id, op).await,
        // Non-owner or absent: indistinguishable (404), so an id isn't a handle.
        None => problem(StatusCode::NOT_FOUND, "not-found", format!("no operation '{id}'"), &id),
    }
}

/// The media type a fresh invocation's response is served with: a per-invocation Content-Type the
/// verb negotiated (ADR-0053) wins over the `produces` of the definition that RAN. Never a lookup
/// made after the run.
fn response_media_type(reqctx: &crate::request::RequestContext) -> Option<String> {
    reqctx.response_content_type().or_else(|| reqctx.ran_produces())
}

/// The `Content-Type` a verb's output is served with: the chosen one when it is a header value.
pub(crate) fn served_media_type(chosen: Option<&str>) -> &str {
    chosen.filter(|c| HeaderValue::from_str(c).is_ok()).unwrap_or("application/octet-stream")
}

/// A stored idempotent result: the media type the original response was served with (a 4-byte
/// big-endian length, 0 for none), then the output bytes.
fn encode_replay(chosen: Option<&str>, bytes: &[u8]) -> Vec<u8> {
    let ct = chosen.unwrap_or("").as_bytes();
    let mut out = Vec::with_capacity(4 + ct.len() + bytes.len());
    out.extend_from_slice(&u32::try_from(ct.len()).unwrap_or(0).to_be_bytes());
    out.extend_from_slice(ct);
    out.extend_from_slice(bytes);
    out
}

/// Marks a stored asynchronous start; as a sync record's length it exceeds any real record, so the
/// two formats cannot be confused.
const ASYNC_REPLAY_MAGIC: [u8; 4] = [0xff; 4];

/// A stored asynchronous start: the magic, a 4-byte big-endian `Location` length, the `Location`,
/// then the accepted `202` body.
fn encode_async_replay(location: &str, body: &[u8]) -> Vec<u8> {
    let loc = location.as_bytes();
    let mut out = Vec::with_capacity(8 + loc.len() + body.len());
    out.extend_from_slice(&ASYNC_REPLAY_MAGIC);
    out.extend_from_slice(&u32::try_from(loc.len()).unwrap_or(0).to_be_bytes());
    out.extend_from_slice(loc);
    out.extend_from_slice(body);
    out
}

/// `None` for a record that is not an asynchronous start (or is cut short).
fn decode_async_replay(stored: &[u8]) -> Option<(String, Vec<u8>)> {
    let rest = stored.strip_prefix(&ASYNC_REPLAY_MAGIC)?;
    let n = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
    let loc = rest.get(4..4usize.checked_add(n)?)?;
    Some((std::str::from_utf8(loc).ok()?.to_string(), rest[4 + n..].to_vec()))
}

/// Split a stored idempotent result back into its media type and bytes; `None` when the record
/// does not parse (the caller answers 500 rather than serving it as data).
fn decode_replay(stored: Vec<u8>) -> Option<(Option<String>, Vec<u8>)> {
    let parsed = stored.get(..4).and_then(|h| {
        let n = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize;
        let ct = stored.get(4..4usize.checked_add(n)?)?;
        let ct = if ct.is_empty() { None } else { Some(std::str::from_utf8(ct).ok()?.to_string()) };
        Some((ct, 4 + n))
    });
    parsed.map(|(ct, at)| (ct, stored[at..].to_vec()))
}

/// Response marker: no media type was declared, so `application/octet-stream` is the host's fallback and
/// not the verb's word. The `/mcp` facet never reads such a body as JSON.
#[derive(Clone, Copy)]
pub(crate) struct UndeclaredMediaType;

/// Response marker: the response is an HTTP verb's own (status, fields, body), so the `/mcp` facet
/// answers it with the draft's envelope (ADR-0161 D15). Crate-private, never a header.
#[derive(Clone, Copy)]
pub(crate) struct HttpVerbResponse;

/// A successful invocation response carrying the chosen media type
/// (the verb's negotiated type, else the `produces` of the definition that ran; ADR-0023), falling back to `application/octet-stream`
/// when none is declared or the declared value is not a valid header (which is also served as an attachment).
///
/// `read_set` is what [`run_read_set`] answered for a fresh run, and `None` for an idempotent replay, which
/// observed no reads.
fn produced_response_with_read_set(bytes: Vec<u8>, chosen: Option<String>, read_set: ReadSetHeader) -> Response {
    // Classify the CHOSEN string itself, never a re-parse of the header, so no value can read as
    // "no type". An invalid header value is sent as octet-stream and hardened as an attachment.
    let undeclared = chosen.is_none();
    let chosen = chosen.unwrap_or_else(|| "application/octet-stream".to_string());
    let ct = HeaderValue::from_str(served_media_type(Some(&chosen)))
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    if undeclared {
        resp.extensions_mut().insert(UndeclaredMediaType);
    }
    let h = resp.headers_mut();
    h.insert(CONTENT_TYPE, ct);
    // A verb's output is attacker-controlled (it may render uploaded object data)
    // and is served on the host's own origin; every type is hardened in one place.
    crate::http_util::harden_verb_output_headers(h, &chosen);
    let (name, value) = match read_set {
        ReadSetHeader::Exact(v) => (READ_SET_HEADER, v),
        ReadSetHeader::Coarse(v) => (READ_SET_COARSE_HEADER, v),
        ReadSetHeader::None => return resp,
    };
    if let Ok(hv) = HeaderValue::from_str(&value) {
        h.insert(name, hv);
    }
    resp
}

/// How long before the request's deadline the read-set filter gives up, so the answer still leaves in time.
const READ_SET_MARGIN: std::time::Duration = std::time::Duration::from_millis(250);

/// The read-set header of a run that ended well. It reads the store once per recorded path, so call it on the
/// blocking pool, inside the run's own hop: the run's permit then bounds it, and a call that already ran is never
/// refused for want of another one. `principal` is the caller, not the owner a `runs_as=owner` verb ran as.
fn run_read_set(
    state: &AppState,
    reqctx: &crate::request::RequestContext,
    chosen: Option<String>,
    principal: &Principal,
    deadline: Option<std::time::Instant>,
) -> ReadSetHeader {
    // #1092: the headers ride the `targeted-invalidation` advertisement, never beyond it. Neither field nor the
    // "capped" warning after a prepared input (ADR-0221 D9).
    if !chosen.is_some_and(|c| crate::discovery::is_presentation_type(&c))
        || !crate::discovery::targeted_invalidation_advertised(state)
        || reqctx.took_prepared_input()
    {
        return ReadSetHeader::None;
    }
    let (raw_paths, capped) = reqctx.read_paths();
    let stop = deadline.and_then(|d| d.checked_sub(READ_SET_MARGIN));
    read_set_headers(state.exec.as_ref(), &raw_paths, capped, principal, stop)
}

/// `Restact-Read-Set` (ADR-0083 half 1).
const READ_SET_HEADER: HeaderName = HeaderName::from_static("restact-read-set");
/// `Restact-Read-Set-Coarse` (ADR-0083 half 1).
const READ_SET_COARSE_HEADER: HeaderName = HeaderName::from_static("restact-read-set-coarse");

/// At most this many paths in an EXACT `Restact-Read-Set` value (ADR-0083).
const MAX_READ_SET_PATHS: usize = 32;
/// At most this many bytes in an EXACT `Restact-Read-Set` header VALUE (2 KiB,
/// ADR-0083). Whichever of this and [`MAX_READ_SET_PATHS`] binds first triggers the
/// coarse fallback.
const MAX_READ_SET_BYTES: usize = 2048;

/// The outcome of building an invocation's ADR-0083 read-set header: emit the exact
/// list, emit the coarse ancestor instead, or emit nothing. [`run_read_set`] and
/// [`read_set_headers`] say when `None` applies; a client reads it as "scope unknown".
enum ReadSetHeader {
    Exact(String),
    Coarse(String),
    None,
}

/// Build the ADR-0083 half-1 read-set header value for one ui+json response.
/// `raw_paths` is the invocation's host-observed, UNFILTERED read-set (sorted,
/// deduplicated — see [`crate::request::RequestContext::read_paths`]); `capped`
/// marks that the collector's internal safety valve was hit, so `raw_paths` is known
/// INCOMPLETE. `principal` is the REQUESTING principal (never a `runs_as=owner`
/// invocation's internal runtime principal).
/// Past `stop` it answers none: a finished run is reported without the header rather than as timed out.
fn read_set_headers(
    exec: &dyn Executor,
    raw_paths: &[String],
    capped: bool,
    principal: &Principal,
    stop: Option<std::time::Instant>,
) -> ReadSetHeader {
    if capped {
        // The true read set is larger than what was tracked. Neither an exact list
        // nor a coarse ancestor can be trusted from a PARTIAL set — a coarse
        // ancestor computed over fewer paths than the truth could come out
        // NARROWER than the real common ancestor, silently under-invalidating,
        // which is exactly the failure ADR-0083 exists to avoid. Fail safe: no
        // header (the client's non-targeted fallback still applies), logged since
        // this indicates an unusually read-heavy invocation worth knowing about.
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_INVOKE,
            "{} capped route_reads={} (MAX_TRACKED_READS exceeded; header omitted)",
            crate::telemetry::facade::LOG_READ_SET,
            raw_paths.len()
        );
        return ReadSetHeader::None;
    }
    // Disclosure filter FIRST (ADR-0083): keep only paths the REQUESTING principal
    // could read directly right now — never the runs-as principal that may have
    // actually performed the read inside the invocation.
    let mut filtered: Vec<String> = Vec::new();
    for p in raw_paths {
        if stop.is_some_and(|s| std::time::Instant::now() >= s) {
            return ReadSetHeader::None;
        }
        match exec.object_directly_readable_checked(p, principal) {
            Ok(true) => filtered.push(p.clone()),
            Ok(false) => {}
            // A list without this path would claim to be complete.
            Err(_) => return ReadSetHeader::None,
        }
    }
    filtered.sort();
    filtered.dedup();
    if filtered.is_empty() {
        // No reads, or nothing survived the disclosure filter: nothing to invalidate
        // on, and the header grammar (`<path>[, <path>]*`) has no empty form — omit
        // it rather than emit a degenerate value.
        return ReadSetHeader::None;
    }
    let joined = filtered.join(", ");
    if filtered.len() <= MAX_READ_SET_PATHS && joined.len() <= MAX_READ_SET_BYTES {
        return ReadSetHeader::Exact(joined);
    }
    // Overflow: the deepest common ancestor of the FILTERED set — ordering is
    // load-bearing (ADR-0083): an unreadable subtree must never surface via the
    // prefix, which is exactly why the ancestor is computed AFTER filtering, never
    // before.
    match common_ancestor(&filtered) {
        Some(anc) => ReadSetHeader::Coarse(anc),
        // The filtered paths share no common path segment at all (e.g. two
        // unrelated top-level roots) — there is no grammar-valid single path that
        // means "any of these", so omit rather than emit an invalid/misleading
        // value. Not expected in practice (a verb's reads are almost always
        // rooted under its own bound object's tree), so logged if it happens.
        None => {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_INVOKE,
                "{} no_common_ancestor paths={} (header omitted)",
                crate::telemetry::facade::LOG_READ_SET,
                filtered.len()
            );
            ReadSetHeader::None
        }
    }
}

/// The deepest common path-segment ancestor of `paths` (non-empty, sorted). `None`
/// if the paths share no common segment at all (no grammar-valid ancestor exists).
fn common_ancestor(paths: &[String]) -> Option<String> {
    let mut segs: Vec<&str> = paths[0].split('/').collect();
    for p in &paths[1..] {
        let other: Vec<&str> = p.split('/').collect();
        let n = segs.iter().zip(other.iter()).take_while(|(a, b)| a == b).count();
        segs.truncate(n);
        if segs.is_empty() {
            return None;
        }
    }
    Some(segs.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_stored_idempotent_result_replays_with_the_type_it_was_served_with() {
        for ct in [Some("text/html"), Some("application/json; charset=utf-8"), None] {
            let (got, bytes) = decode_replay(encode_replay(ct, b"body")).expect("a well-formed record parses");
            assert_eq!((got.as_deref(), bytes.as_slice()), (ct, &b"body"[..]));
        }
        let whole = encode_replay(Some("text/html"), b"body");
        assert_eq!(decode_replay(whole[..3].to_vec()), None, "a record cut inside the length is an error");
        assert_eq!(decode_replay(whole[..6].to_vec()), None, "a record cut inside the type is an error");
        assert_eq!(decode_replay(vec![0, 0, 0, 9, 1]), None, "an oversized length is an error");
        assert_eq!(decode_replay(vec![0xff, 0xff, 0xff, 0xff]), None, "a maximal length is an error");
        assert_eq!(decode_replay(vec![0, 0, 0, 2, 0xff, 0xfe]), None, "a non-UTF-8 type is an error");
    }

    /// The async-operation id's suffix is load-bearing: it is what stops a
    /// sequential id from being a handle onto another caller's work. The
    /// existing HTTP test (`async_op_ids_are_unguessable_and_owner_scoped`)
    /// only asserts the id's LENGTH, so a `getrandom` call that silently
    /// returned nothing would leave the suffix a constant 22 'A's — the
    /// base64 of sixteen zero bytes — and still pass. Pin the property
    /// itself, at the one function that reads the CSPRNG.
    #[test]
    fn random_op_suffix_is_actually_random() {
        const ZEROS: &str = "AAAAAAAAAAAAAAAAAAAAAA"; // URL_SAFE_NO_PAD of [0u8; 16]
        let a = random_op_suffix();
        let b = random_op_suffix();
        assert_eq!(a.len(), ZEROS.len(), "suffix width changed: {a}");
        assert_ne!(a, ZEROS, "the CSPRNG read produced all-zero bytes");
        assert_ne!(a, b, "two suffixes must not collide: {a} == {b}");
    }

    /// M2.2: the wasm limiter bounds concurrent execution. With a 1-permit
    /// semaphore, four tasks serialize — only one closure runs at a time — proving
    /// the permit is held across the blocking work (a burst can't pin the pool).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn run_wasm_blocking_bounds_concurrency() {
        let limiter = Arc::new(tokio::sync::Semaphore::new(1));
        let running = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let (l, run, mx) = (limiter.clone(), running.clone(), max_seen.clone());
            handles.push(tokio::spawn(async move {
                run_wasm_blocking(&l, move || {
                    let cur = run.fetch_add(1, Ordering::SeqCst) + 1;
                    mx.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    run.fetch_sub(1, Ordering::SeqCst);
                })
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_seen.load(Ordering::SeqCst), 1, "a 1-permit limiter must serialize wasm");
    }

    // ---- ADR-0083 half 1: `common_ancestor` + `read_set_headers` -------------

    #[test]
    fn common_ancestor_of_siblings_and_of_a_single_path() {
        assert_eq!(common_ancestor(&["ws/w1/pages/p1".into(), "ws/w1/pages/p2".into()]), Some("ws/w1/pages".into()));
        assert_eq!(common_ancestor(&["ws/w1/pages/p1".into(), "ws/w1/tables/t1".into()]), Some("ws/w1".into()));
        // A single path is its own (trivial) ancestor.
        assert_eq!(common_ancestor(&["only/one".into()]), Some("only/one".into()));
        // No shared top-level segment at all → no grammar-valid ancestor.
        assert_eq!(common_ancestor(&["a/x".into(), "b/y".into()]), None);
    }

    fn mem_exec() -> WasmtimeExecutor {
        let store: Arc<dyn crate::store::Store> = Arc::new(crate::store::MemStore::new());
        WasmtimeExecutor::new(store).expect("build executor")
    }

    fn anon() -> Principal {
        Principal::anonymous()
    }

    fn alice() -> Principal {
        Principal { subject: Some("alice".into()), ..Principal::anonymous() }
    }

    /// Seed `path` as a plain public object (readable by anyone).
    fn seed_public(exec: &WasmtimeExecutor, path: &str) {
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("k".to_string(), serde_json::Value::from("v".to_string()));
        exec.object_put(path, &anon(), attrs, None).expect("put");
    }

    #[test]
    fn read_set_headers_capped_omits_both_headers() {
        let exec = mem_exec();
        let out = read_set_headers(&exec, &["a/1".to_string()], true, &anon(), None);
        assert!(matches!(out, ReadSetHeader::None));
    }

    #[test]
    fn read_set_headers_with_a_failed_read_answers_none() {
        let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(crate::store::MemStore::new()));
        let exec = WasmtimeExecutor::new(store.clone()).expect("build executor");
        seed_public(&exec, "pub/1");
        seed_public(&exec, "pub/2");
        let raw = vec!["pub/1".to_string(), "pub/2".to_string()];
        assert!(matches!(read_set_headers(&exec, &raw, false, &anon(), None), ReadSetHeader::Exact(_)));
        store.fail_get_attrs("pub/2");
        assert!(matches!(read_set_headers(&exec, &raw, false, &anon(), None), ReadSetHeader::None));
    }

    #[test]
    fn read_set_headers_past_the_stop_answers_none() {
        let exec = mem_exec();
        seed_public(&exec, "pub/1");
        let raw = vec!["pub/1".to_string()];
        let past = Some(std::time::Instant::now());
        assert!(matches!(read_set_headers(&exec, &raw, false, &anon(), past), ReadSetHeader::None));
        let later = Some(std::time::Instant::now() + std::time::Duration::from_secs(600));
        assert!(matches!(read_set_headers(&exec, &raw, false, &anon(), later), ReadSetHeader::Exact(_)));
    }

    #[test]
    fn read_set_headers_disclosure_filter_drops_unreadable_paths() {
        let exec = mem_exec();
        seed_public(&exec, "pub/1");
        // A never-created path: not readable by anyone (absent, not just denied).
        let raw = vec!["pub/1".to_string(), "nope/never-created".to_string()];
        match read_set_headers(&exec, &raw, false, &anon(), None) {
            ReadSetHeader::Exact(v) => assert_eq!(v, "pub/1"),
            _ => panic!("expected an exact single-path header, got a different outcome"),
        }
    }

    #[test]
    fn read_set_headers_empty_after_filtering_omits_the_header() {
        let exec = mem_exec();
        // `sec/1` exists but is owner-only; `anon()` cannot read it directly.
        let mut sec = std::collections::BTreeMap::new();
        sec.insert("$policy".to_string(), serde_json::Value::from(r#"{"read":["sub:alice"]}"#.to_string()));
        sec.insert("k".to_string(), serde_json::Value::from("v".to_string()));
        exec.object_put("sec/1", &alice(), sec, None).expect("put");
        let out = read_set_headers(&exec, &["sec/1".to_string()], false, &anon(), None);
        assert!(matches!(out, ReadSetHeader::None));
    }

    #[test]
    fn read_set_headers_byte_bound_overflow_coarsens_even_under_32_paths() {
        // The 2 KiB byte bound can bind before the 32-path count does: a handful of
        // long sibling paths that together exceed MAX_READ_SET_BYTES.
        let exec = mem_exec();
        let padding = "x".repeat(200);
        let mut raw = Vec::new();
        for i in 0..10 {
            let p = format!("workspace/{padding}/item-{i:03}");
            seed_public(&exec, &p);
            raw.push(p);
        }
        let joined_len: usize = raw.iter().map(|p| p.len() + 2).sum();
        assert!(joined_len > MAX_READ_SET_BYTES, "fixture must actually exceed the byte bound: {joined_len}");
        match read_set_headers(&exec, &raw, false, &anon(), None) {
            ReadSetHeader::Coarse(anc) => {
                assert_eq!(anc, format!("workspace/{padding}"));
            }
            _ => panic!("expected the byte bound to trigger the coarse fallback"),
        }
    }

    #[test]
    fn read_set_headers_no_common_ancestor_after_filtering_omits_the_header() {
        // Force overflow with two disjoint root trees so the FILTERED set (both
        // paths are public and readable) has no common path segment at all.
        let exec = mem_exec();
        let mut raw = Vec::new();
        for i in 0..20 {
            let p = format!("root-a/item-{i}");
            seed_public(&exec, &p);
            raw.push(p);
        }
        for i in 0..20 {
            let p = format!("root-b/item-{i}");
            seed_public(&exec, &p);
            raw.push(p);
        }
        let out = read_set_headers(&exec, &raw, false, &anon(), None);
        assert!(matches!(out, ReadSetHeader::None));
    }

    // ---- ADR-0187: the scope an idempotent original ran under is stored with its record ------------------

    fn scope_of(v: &str) -> crate::write_scope::WriteScope {
        crate::write_scope::WriteScope::parse_value(v).expect("a valid scope")
    }

    /// One record of each inner format a result is stored in.
    fn inner_records() -> Vec<(&'static str, Vec<u8>)> {
        let out = crate::http_verb::frame::HttpOutcome {
            status: 201,
            headers: vec![("x-a".into(), "b".into())],
            content_type: Some("text/plain".into()),
            body: b"hello".to_vec(),
        };
        vec![
            ("sync", encode_replay(Some("text/html"), b"body")),
            ("http", encode_http_replay(&out, Some("text/plain"))),
            ("async", encode_async_replay("/operations/op-1", b"{\"done\":false}")),
            ("unknown", vec![ENVELOPE_UNKNOWN]),
            ("refusal", encode_refusal_replay(&InvokeError::PropertyFinal("p".into())).expect("a refusal is stored")),
        ]
    }

    fn remote(status: u16, code: &str) -> InvokeError {
        InvokeError::Remote { status, code: code.into(), detail: "d".into(), over_limit: false }
    }

    // A worker's status number is not trusted: the code names the status (ADR-0147).
    #[test]
    fn a_stored_refusal_takes_its_status_from_the_code() {
        let state = crate::tests::http_tests::fresh_state();
        let stored = encode_refusal_replay(&remote(200, "forbidden")).expect("stored");
        assert_eq!(replay_response(&state, "ws:act", stored, false).status(), StatusCode::FORBIDDEN);
        let stored = encode_refusal_replay(&remote(200, "property-final")).expect("stored");
        assert_eq!(replay_response(&state, "ws:act", stored, false).status(), StatusCode::CONFLICT);
        for code in ["not-found", "quota", "internal", "ok"] {
            assert!(encode_refusal_replay(&remote(403, code)).is_none(), "{code} is no property refusal");
        }
    }

    #[test]
    fn a_damaged_refusal_record_is_unreadable_not_a_success() {
        let state = crate::tests::http_tests::fresh_state();
        let stored = encode_refusal_replay(&InvokeError::PropertyFinal("detail".into())).expect("stored");
        let mut other = vec![ENVELOPE_REFUSAL];
        put_len_prefixed(&mut other, b"not-found");
        put_len_prefixed(&mut other, b"d");
        let mut long = stored.clone();
        long.push(b'x');
        let cuts = (1..stored.len()).map(|n| stored[..n].to_vec());
        for record in cuts.chain([other, long]) {
            for http in [false, true] {
                let got = replay_response(&state, "ws:act", record.clone(), http).status();
                assert_eq!(got, StatusCode::INTERNAL_SERVER_ERROR, "{record:?} http={http}");
            }
        }
    }

    #[test]
    fn a_scoped_record_wraps_every_inner_format_and_unwraps_to_it() {
        for text in [r#""ws/1", "ws/2""#, "none"] {
            let ws = scope_of(text);
            for (what, inner) in inner_records() {
                let stored = wrap_scoped(Some(&ws), inner.clone());
                assert_eq!(stored[0], ENVELOPE_SCOPED, "{what}: a scoped record opens with the scoped marker");
                let (echo, rest) = unwrap_scoped(&stored).unwrap_or_else(|| panic!("{what} under {text}: unreadable"));
                assert_eq!(echo.as_ref(), Some(&ws.echo), "{what}: the scope text survives");
                assert_eq!(rest, inner.as_slice(), "{what}: the inner record is intact");
            }
        }
    }

    #[test]
    fn an_unscoped_record_is_stored_unchanged_and_reads_as_unscoped() {
        for (what, inner) in inner_records() {
            assert_eq!(wrap_scoped(None, inner.clone()), inner, "{what}: no scope, no wrapper");
            let (echo, rest) = unwrap_scoped(&inner)
                .unwrap_or_else(|| panic!("{what}: a record from before the feature is unreadable"));
            assert!(echo.is_none(), "{what}: a record from before the feature has no scope");
            assert_eq!(rest, inner.as_slice(), "{what}: and is read whole");
        }
        // The marker is a byte no unscoped record opens with: a sync record opens with the high byte of a
        // length (0), HTTP v2 with 2, the unknown marker with 3, an async start with 0xff.
        for (what, inner) in inner_records() {
            assert_ne!(inner[0], ENVELOPE_SCOPED, "{what}: the scoped marker is free");
        }
    }

    #[test]
    fn a_damaged_scoped_record_is_unreadable_not_unscoped() {
        let ws = scope_of(r#""ws/1""#);
        let stored = wrap_scoped(Some(&ws), encode_replay(None, b"x"));
        for cut in [1, 3, 5, 7] {
            assert!(unwrap_scoped(&stored[..cut]).is_none(), "cut at {cut}");
        }
        // A length that runs past the record, and scope text that is no scope, are refused rather than served unscoped.
        assert!(unwrap_scoped(&[ENVELOPE_SCOPED, 0, 0, 0, 9, b'x']).is_none());
        let mut bad = vec![ENVELOPE_SCOPED, 0, 0, 0, 5];
        bad.extend_from_slice(b"nope!");
        bad.extend_from_slice(&encode_replay(None, b"x"));
        assert!(unwrap_scoped(&bad).is_none(), "text that is not a scope");
    }

    fn replayed(resp: &Response) -> Option<Option<String>> {
        resp.extensions()
            .get::<crate::write_scope::ReplayedScope>()
            .map(|r| r.0.as_ref().map(|v| v.to_str().expect("ascii").to_string()))
    }

    #[test]
    fn a_replay_carries_the_original_scope_over_every_record_format() {
        let state = crate::tests::http_tests::fresh_state();
        let ws = scope_of(r#""ws/1""#);
        for (what, inner) in inner_records() {
            let http = what == "http";
            let scoped = replay_response(&state, "ws:act", wrap_scoped(Some(&ws), inner.clone()), http);
            assert_eq!(
                replayed(&scoped),
                Some(Some(r#""ws/1""#.to_string())),
                "{what}: a scoped original's replay names its scope"
            );
            let unscoped = replay_response(&state, "ws:act", inner, http);
            assert_eq!(
                replayed(&unscoped),
                Some(None),
                "{what}: an unscoped original's replay names none, whatever the replaying request sent"
            );
        }
        let unknown = replay_response(&state, "ws:act", wrap_scoped(Some(&ws), vec![ENVELOPE_UNKNOWN]), false);
        assert_eq!(
            unknown.status(),
            StatusCode::CONFLICT,
            "the unknown-outcome marker still answers 409 inside the wrapper"
        );
        assert_eq!(unknown.headers().get(axum::http::header::RETRY_AFTER), None, "a retry of it can never succeed");
        let accepted = replay_response(
            &state,
            "ws:act",
            wrap_scoped(Some(&ws), encode_async_replay("/operations/op-1", b"{}")),
            false,
        );
        assert_eq!(accepted.status(), StatusCode::ACCEPTED);
        assert_eq!(accepted.headers().get(LOCATION).and_then(|v| v.to_str().ok()), Some("/operations/op-1"));
        let broken = replay_response(&state, "ws:act", vec![ENVELOPE_SCOPED, 0, 0], false);
        assert_eq!(broken.status(), StatusCode::INTERNAL_SERVER_ERROR, "a damaged scoped record is never served");
        assert_eq!(replayed(&broken), None, "and claims no scope");
    }
}
