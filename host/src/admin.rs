//! The operator clean-reset endpoint (`POST /admin/reset`, ADR-0047).
//!
//! Semantics: equivalence to "stop the process, delete the durable state, start
//! the process" — without restarting. The handler wipes everything tenants have
//! accumulated (deployments + blobs, object state, registrations, event rings +
//! durable log, quota tallies, idempotency cache, operations table, script
//! runtimes/caches) and then re-runs the SAME idempotent startup wiring (runners, then the seeds), so
//! the host lands exactly on its post-boot baseline. Deliberate survivors
//! (the event `seq` counter, op counter, content-addressed compile caches,
//! per-key lock map) are documented on [`EventBus::reset`] and
//! [`WasmtimeExecutor::reset`] — and in the ADR.
//!
//! Deny-by-default: without `RESTACT_ADMIN_RESET` the route (OPTIONS included)
//! answers 404, indistinguishable from no route. When configured, the value is
//! an OR-list of the canonical subject matchers (`role:…`, `sub:…`, `public`,
//! …); the M3 rule still denies an anonymous POST once ANY auth is configured.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;

use crate::app_state::AppState;
use crate::http_util::{json_response, problem};
use crate::{authenticate_in_span, deny_anonymous_mutation};

const ROUTE: &str = "/admin/reset";

/// How long the quiesce waits for in-flight wasm to drain before the reset refuses (ADR-0047).
const QUIESCE_TIMEOUT_SECS: u64 = 10;

/// A refusal that precedes every wipe: `503 unavailable`, safe to retry.
fn unavailable(detail: &str) -> Response {
    let mut resp = problem(StatusCode::SERVICE_UNAVAILABLE, "unavailable", detail.into(), ROUTE);
    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, axum::http::HeaderValue::from_static("1"));
    resp
}

/// Route-level off-gate: off -> 404 for every method, so a stray verb never reveals the route.
pub(crate) async fn off_gate(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if state.reset_policy.is_none() {
        return not_configured();
    }
    next.run(req).await
}

fn not_configured() -> Response {
    crate::http_util::not_found_response(ROUTE)
}

/// What a write answers while a reset holds the reset gate or waits for it.
pub(crate) fn reset_refusal(route: &str) -> Response {
    crate::http_util::invoke_error_to_problem(route, crate::registry::Unready::Rebuilding.into())
}

pub(crate) async fn admin_reset(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    // Gate first (404 when off — deny-by-default, nothing to probe), then
    // authenticate, then the M3 anonymous-mutation rule, then the matcher.
    let Some(policy) = state.reset_policy.clone() else {
        return not_configured();
    };
    let (principal, deleg) = match authenticate_in_span(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // ADR-0092 D4: admin operations are never permitted for a sub-token.
    if let Some(resp) = crate::sub_tokens::deny_unscoped(&principal, ROUTE) {
        return resp;
    }
    // ADR-0109 D7: host administration is not an application outcome, so it is
    // refused under delegation, whatever the grant.
    if let Some(resp) = crate::delegation::deny_surface(&deleg, ROUTE) {
        return resp;
    }
    if let Some(deny) = deny_anonymous_mutation(&state, &principal, &Method::POST) {
        return deny;
    }
    // There is no resource context here: `owner`/`prop:` matchers were rejected
    // at startup, so the owner argument below can never admit anyone.
    if !policy.iter().any(|s| s.matches(&principal, "")) {
        return problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            "caller matches no RESTACT_ADMIN_RESET subject".into(),
            ROUTE,
        );
    }
    // ADR-0125 D5: one admin operation at a time, taken before the quiesce so a refused reset
    // never drains the wasm permits.
    let guard = match state.admin_lock.try_acquire("reset") {
        Ok(g) => g,
        Err(op) => {
            return problem(
                StatusCode::CONFLICT,
                "conflict",
                format!("a {op} is in progress; retry when it finishes"),
                ROUTE,
            )
        }
    };
    // One detached task owns the lock guard and the quiesce permits and runs the whole sequence,
    // so a client that disconnects (or the request timeout) cannot release the lock with the
    // store wiped and the reseed unrun, nor let invocations resume mid-wipe.
    let st = state.clone();
    let task = tokio::spawn(async move {
        let _guard = guard;
        // Hold the whole wasm in-flight budget before the wipe, or a deploy could claim a built-in's
        // route before the reseed registers it; a reset that cannot quiesce changes nothing (ADR-0047).
        if st.wasm_permits == 0 {
            return Err(unavailable(
                "the wasm in-flight cap is unbounded (RESTACT_MAX_WASM_INFLIGHT=0), so the reset cannot quiesce running invocations; the reset changed nothing",
            ));
        }
        let Ok(budget) = u32::try_from(st.wasm_permits) else {
            return Err(unavailable(
                "the wasm in-flight cap (RESTACT_MAX_WASM_INFLIGHT) is above 4294967295, more than the reset can hold to quiesce running invocations; the reset changed nothing",
            ));
        };
        // One limit covers the permits and the reset gate together.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(QUIESCE_TIMEOUT_SECS);
        let _permits = match tokio::time::timeout_at(deadline, st.wasm_limiter.clone().acquire_many_owned(budget)).await
        {
            Ok(Ok(p)) => p,
            _ => {
                return Err(unavailable(
                    "running invocations did not finish in time; the reset changed nothing; run it again",
                ))
            }
        };
        // Property writes, verb removals and ownership moves hold no permit: each shares the reset gate (ADR-0047).
        let Ok(_hold) = tokio::time::timeout_at(deadline, st.reset_gate.hold()).await else {
            return Err(unavailable("running writes did not finish in time; the reset changed nothing; run it again"));
        };
        // ADR-0164 D4: a priority lease on the compile scheduler, taken after the quiesce and before the
        // first wipe, so a refusal changes nothing. It waits for a running compile, at most one backstop;
        // on timeout the permits and the lock are released and nothing was wiped.
        let lease = match st.exec.compile_scheduler() {
            Some(sched) => match sched.acquire_priority().await {
                Some(l) => Some(l),
                None => return Err(unavailable("the host is busy compiling; the reset changed nothing; run it again")),
            },
            None => None,
        };
        // The seed plan is made before anything is wiped (ADR-0193 D6): a manifest that no longer plans refuses the
        // reset with the store untouched. The reads are synchronous, so off the reactor too.
        let st_plan = st.clone();
        let plan = match tokio::task::spawn_blocking(move || crate::seed::plan_from_env(&st_plan)).await {
            Ok(Ok(plan)) => plan,
            Ok(Err(e)) => {
                return Err(problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    format!("the reset changed nothing; the seed plan was refused: {e}"),
                    ROUTE,
                ))
            }
            Err(join) => {
                return Err(problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    format!(
                        "the reset changed nothing; {}",
                        crate::http_util::task_failed!(crate::telemetry::facade::TARGET_MGMT, "seed plan", ROUTE, join)
                    ),
                    ROUTE,
                ))
            }
        };
        // The wipe + reseed do synchronous store I/O — run them off the reactor.
        let st2 = st.clone();
        let wiped = tokio::task::spawn_blocking(move || {
            crate::store::test_pause("RESTACT_TEST_RESET_PAUSE_DIR");
            // Look-ups that find nothing are refused from here until the reseed has ended.
            let mark = st2.reset_gate.mark();
            st2.exec.reset()?;
            // RegState may hold a store handle distinct from the executor's (the
            // test harness does); clear it through its own handle — idempotent with
            // the executor's wipe when they share one store.
            st2.regs.clear();
            Ok::<_, crate::wasm_exec::InvokeError>(mark)
        })
        .await;
        let mark = match wiped {
            // The log says what is left; the client gets a fixed text.
            Ok(Err(e)) => {
                tracing::error!(target: crate::telemetry::facade::TARGET_MGMT, "reset failed: {e:?}");
                return Err(problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "the reset could not be completed".to_string(),
                    ROUTE,
                ));
            }
            Err(join) => {
                return Err(problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    crate::http_util::task_failed!(crate::telemetry::facade::TARGET_MGMT, "reset", ROUTE, join)
                        .to_string(),
                    ROUTE,
                ))
            }
            Ok(Ok(mark)) => mark,
        };
        // Fresh idempotency cache + operations table behind the SharedState seam (both
        // attacker-influenced; entries vanishing mid-flight is already tolerated by
        // their consumers). The op COUNTER survives so async op ids stay unique.
        st.shared.reset();
        // Reseed: the startup sequence on the plan made above. The runners register before the seeds apply, so a
        // required seed that fails answers 500 with the host serving its tiers (ADR-0193 D6).
        // The lease and the quiesce permits stay held until the reseed returns: the builtins compile
        // outside the scheduler's queue, so the lease is what keeps a request's compile from sharing the
        // box with them, and the permits keep a verb from running against a half-seeded registry.
        let st3 = st.clone();
        let seeded = tokio::task::spawn_blocking(move || {
            let _mark = mark;
            let turn = match lease {
                Some(l) => crate::bootstrap::CompileTurn::Reseed(l),
                None => crate::bootstrap::CompileTurn::Boot,
            };
            crate::bootstrap::bootstrap_with(&st3, turn, plan)
        })
        .await
        .map_err(|join| {
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                crate::http_util::task_failed!(
                    crate::telemetry::facade::TARGET_MGMT,
                    "post-reset bootstrap",
                    ROUTE,
                    join
                )
                .to_string(),
                ROUTE,
            )
        })?;
        seeded.map_err(|e| {
            problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", format!("store reset; seeding failed: {e}"), ROUTE)
        })
    });
    match task.await {
        Ok(Ok(())) => {}
        Ok(Err(resp)) => return resp,
        Err(join) => {
            return problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                crate::http_util::task_failed!(crate::telemetry::facade::TARGET_MGMT, "reset", ROUTE, join).to_string(),
                ROUTE,
            )
        }
    }
    json_response(StatusCode::OK, serde_json::json!({ "reset": true }))
}
