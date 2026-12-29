//! ADR-0109 D4/D5/D7: the delegation record that rides BESIDE a delegated
//! principal, and the two refusals every edge draws from it.
//!
//! The record is never a field of [`crate::auth::Principal`] (D4): a switch or a
//! hook synthesizes a fresh principal with `..Default::default()`, which would
//! drop such a field silently. `authenticate_request` returns it beside the
//! principal and each edge decides with one of the two helpers here:
//!
//! - [`deny_surface`]: a surface refused under delegation outright (D7), for a
//!   read-only AND a write grant;
//! - [`deny_change`]: a request that is a change, refused for a read-only grant
//!   (D5), decided from the method and the grant alone, before policy or
//!   existence, so it is no existence oracle. The MCP facet has no method until its
//!   route resolves, so it calls this then, still before policy (ADR-0188 D3).
//!
//! Both answer `403` with the `delegation-bound` code.

use axum::http::{Method, StatusCode};
use axum::response::Response;

use crate::http_util::problem;

/// What the request was authenticated as the instrument of (D4 step 4): the
/// actor, the grant, and the grant's `read_only` as stored NOW (per request, so
/// a `PATCH` takes effect on the next request).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Delegation {
    pub(crate) actor: String,
    pub(crate) grant: String,
    pub(crate) read_only: bool,
}

/// The one `403 delegation-bound` answer.
pub(crate) fn bound(route_for_problem: &str, detail: &str) -> Response {
    problem(StatusCode::FORBIDDEN, "delegation-bound", detail.into(), route_for_problem)
}

/// A surface refused under delegation outright (D7): SSE, embedder custom
/// routes, the administrative routes, the grants API and the sub-token mint.
/// `None` for a request that is not delegated.
pub(crate) fn deny_surface(d: &Option<Delegation>, route_for_problem: &str) -> Option<Response> {
    d.as_ref().map(|_| bound(route_for_problem, "a delegated token may not use this surface"))
}

/// A change refused to a read-only grant (D5): everything except `GET` (and
/// `HEAD`, which every dispatcher normalizes to `GET` or admits explicitly).
pub(crate) fn deny_change(d: &Option<Delegation>, method: &Method, route_for_problem: &str) -> Option<Response> {
    let d = d.as_ref()?;
    if d.read_only && !matches!(*method, Method::GET | Method::HEAD) {
        return Some(bound(route_for_problem, "this delegation grant is read-only"));
    }
    None
}

/// The header names withheld from a verb under delegation (D7): a native verb is
/// never handed the raw delegated bearer to replay.
pub(crate) fn withheld_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
}

/// What a recorded grant allows RIGHT NOW (ADR-0109 D6 b/c): the one reading of
/// "is this grant live, and is it read-only" every stamp and registration check
/// shares. Read from the durable store on every call -- there is no cache, so a
/// revocation or a `read_only` flip is seen by the very next check, in the
/// parent and in a process-isolation worker alike (which has its own handle on
/// the same store). The liveness predicate is the one used for a
/// delegated request (`GrantRecord::binds_its_actor`), never a second one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrantState {
    /// Expired, revoked (no record), never exchanged, or unreadable. A store
    /// error fails CLOSED: the code stays paused rather than running as its
    /// owner on a grant nobody could confirm.
    Dead,
    ReadOnly,
    Write,
}

pub(crate) fn grant_state(node_live: bool, store: &dyn crate::store::Store, grant: &str) -> GrantState {
    grant_state_and_actor(node_live, store, grant).0
}

/// [`grant_state`] and, from the SAME store read, the grant's actor id when the grant is
/// live (`Write` or `ReadOnly`). One read means the liveness verdict and the actor a
/// firing carries (D6 b) can never disagree, and a failed read is `Dead` -- never a live
/// grant with a missing actor.
pub(crate) fn grant_state_and_actor(
    node_live: bool,
    store: &dyn crate::store::Store,
    grant: &str,
) -> (GrantState, Option<String>) {
    // ADR-0109 D12 "what off means" + multi-node: a node running with the switch
    // off treats EVERY grant as not live, even one another node created after
    // this node booted. This is the one seam the three D6 b/c sites share, so
    // mixed settings fail closed at all of them.
    if !node_live {
        return (GrantState::Dead, None);
    }
    // A grant naming a refused subject or actor is dead to installed work, though it still binds (ADR-0225 D5).
    let refused = crate::refused_subjects::of_tree();
    match store.grant(grant) {
        Ok(Some(g))
            if g.binds_its_actor(crate::store::now_unix())
                && !refused.contains(&g.subject)
                && !refused.contains(g.actor_id()) =>
        {
            let actor = Some(g.actor_id().to_string());
            if g.read_only {
                (GrantState::ReadOnly, actor)
            } else {
                (GrantState::Write, actor)
            }
        }
        Ok(_) => (GrantState::Dead, None),
        Err(e) => {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_STORE,
                "delegation: grant read failed, treating the grant as dead: {e}"
            );
            (GrantState::Dead, None)
        }
    }
}

/// Is code that follows `grant` paused right now? A dead grant pauses everything;
/// a read-only grant pauses actions (hooks and registration firings are actions)
/// and lets a function run (D6 b/c: read-only blocks changes only).
pub(crate) fn paused(node_live: bool, store: &dyn crate::store::Store, grant: &str, is_action: bool) -> bool {
    match grant_state(node_live, store, grant) {
        GrantState::Dead => true,
        GrantState::ReadOnly => is_action,
        GrantState::Write => false,
    }
}

// ---- the request's own writes: the `actor` of lifecycle events (D9) ---------

thread_local! {
    /// The delegated actor of the data-plane write now running on this thread.
    static REQUEST_ACTOR: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` (a synchronous data-plane write) with `actor` as the delegated actor
/// whose request it is. ADR-0109 D9: the lifecycle events that write
/// auto-publishes gain an optional `actor` member beside `subject`. The delegation
/// record is never a field of `Principal` (D4 step 4), so it reaches the event
/// publisher and the provenance stamp on this thread, scoped to the one write and
/// restored on exit. For a write made in a frame, the frame's record
/// (`HostState::actor`) is the source: each frame write site re-scopes this to the
/// FRAME's actor, so it can never be inherited from the thread (D6 a).
pub(crate) fn with_request_actor<R>(actor: Option<String>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            REQUEST_ACTOR.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(REQUEST_ACTOR.with(|c| c.replace(actor)));
    f()
}

thread_local! {
    /// Is the invocation now running on this thread made under a delegation?
    static INVOKE_DELEGATED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` (a synchronous invoke on the blocking pool) as a delegated request
/// or not. ADR-0109 D9: `restact.caller.kind` is `delegated` on the invoke span
/// and metrics too. The executor has only the `Principal` (the record is never a
/// field of it, D4 step 4), so the request path states it here, scoped to the one
/// invoke and restored on exit. It reads a label, never an identity or a grant.
pub(crate) fn with_invoke_delegated<R>(delegated: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            INVOKE_DELEGATED.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(INVOKE_DELEGATED.with(|c| c.replace(delegated)));
    f()
}

/// Is the invoke running on this thread a delegated request's?
pub(crate) fn invoke_delegated() -> bool {
    INVOKE_DELEGATED.with(std::cell::Cell::get)
}

thread_local! {
    /// The delegation actor of the ROOT frame the next `Executor::invoke` on this
    /// thread starts (ADR-0109 D6 a).
    static INVOKE_ACTOR: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` (a synchronous `Executor::invoke`) so that the root frame it starts
/// carries `actor`. The `Executor` trait takes a `Principal` only and the
/// delegation record is never a field of it (D4 step 4), so the record reaches
/// the executor on this thread, scoped to the one invoke and restored on exit.
/// This is the ONLY hand-off: `run_tree` reads it once into the root frame's
/// `HostState`, and every later frame, hook, async continuation and worker gets
/// the record from the frame it descends from, never from this thread-local.
/// Distinct from [`with_invoke_delegated`], which only labels telemetry: a
/// registration firing carries an actor but is not a delegated REQUEST (G9).
pub(crate) fn with_invoke_actor<R>(actor: Option<String>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            INVOKE_ACTOR.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(INVOKE_ACTOR.with(|c| c.replace(actor)));
    f()
}

thread_local! {
    /// The next `Executor::invoke` on this thread starts a registration firing (ADR-0196 D1).
    static IN_FIRING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` (a synchronous `Executor::invoke`) as a registration firing, whose registrant lends its authority to the
/// target and everything below it (ADR-0196 D1). Like the actor, read once at the root and never by a later frame.
pub(crate) fn with_firing<R>(firing: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            IN_FIRING.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(IN_FIRING.with(|c| c.replace(firing)));
    f()
}

thread_local! {
    /// The owner the registration pinned for its target at create, for the firing now starting (ADR-0197).
    static FIRING_TARGET_OWNER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` (a synchronous `Executor::invoke`) with the owner a firing's registration pinned for its target. Read once
/// at the root, like the firing mark; a firing with none reaches only its registrant's own verbs.
pub(crate) fn with_firing_target_owner<R>(owner: Option<String>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FIRING_TARGET_OWNER.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(FIRING_TARGET_OWNER.with(|c| c.replace(owner)));
    f()
}

/// The owner the firing now starting on this thread pinned for its target.
pub(crate) fn firing_target_owner() -> Option<String> {
    FIRING_TARGET_OWNER.with(|c| c.borrow().clone())
}

/// Whether the invoke now starting on this thread is a registration firing.
pub(crate) fn in_firing() -> bool {
    IN_FIRING.with(std::cell::Cell::get)
}

/// The actor the root frame of the invoke now starting on this thread carries.
pub(crate) fn invoke_actor() -> Option<String> {
    INVOKE_ACTOR.with(|c| c.borrow().clone())
}

/// The actor of the request whose own write is running on this thread, if it ran
/// under delegation.
pub(crate) fn request_actor() -> Option<String> {
    REQUEST_ACTOR.with(|c| c.borrow().clone())
}
