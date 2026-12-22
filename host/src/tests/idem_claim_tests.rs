//! A keyed action's Idempotency-Key claim must outlive the verb, not the request future: a
//! client that times out or disconnects and retries must not start a second execution while the
//! first still runs (single-flight is what the header exists for).
//!
//! The verb is `examples/clock-probe-sdk` in `sleep:<ms>` mode: it parks inside the blocking
//! task for a known wall time, so "the request future is gone but the verb is still running" is
//! a fixed window rather than a race. The request future is dropped by aborting its task once the
//! verb holds a wasm permit.
use crate::app_state::AppState;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;

const SECRET: &[u8] = b"idem-claim-secret";
const CLOCK: &str = "examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm";
/// How long the first run keeps executing after its request future is dropped.
const RUN_MS: u64 = 2_000;
/// Upper bound for every poll, so a hung run fails the test instead of hanging it.
const DEADLINE: Duration = Duration::from_secs(10);

fn clock() -> Option<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(CLOCK);
    match std::fs::read(p) {
        Ok(v) => Some(v),
        Err(_) if std::env::var("RESTACT_REQUIRE_SDK").as_deref() == Ok("1") => {
            panic!("RESTACT_REQUIRE_SDK=1 but {CLOCK} is not built")
        }
        Err(_) => {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, CLOCK);
            None
        }
    }
}

fn mint(sub: &str) -> String {
    crate::auth::mint_hs256(&serde_json::json!({"sub": sub, "exp": 9_999_999_999u64}), SECRET)
}

fn state() -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default())
}

fn call(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    key: Option<&str>,
    ct: Option<&str>,
    body: &str,
) -> impl std::future::Future<Output = (StatusCode, String)> {
    call_with(st, "alice", method, uri, key, ct, body)
}

fn call_as(
    st: &Arc<AppState>,
    who: &str,
    method: &str,
    uri: &str,
    key: Option<&str>,
    body: &str,
) -> impl std::future::Future<Output = (StatusCode, String)> {
    call_with(st, who, method, uri, key, None, body)
}

fn call_with(
    st: &Arc<AppState>,
    who: &str,
    method: &str,
    uri: &str,
    key: Option<&str>,
    ct: Option<&str>,
    body: &str,
) -> impl std::future::Future<Output = (StatusCode, String)> {
    let mut b =
        Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {}", mint(who)));
    if let Some(k) = key {
        b = b.header("idempotency-key", k);
    }
    if let Some(ct) = ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    let req = b.body(Body::from(body.to_string())).unwrap();
    let router = crate::build_router(st.clone(), Vec::new());
    async move {
        let resp = router.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }
}

async fn deploy(st: &Arc<AppState>, verb: &str, extra: &str, wasm: &[u8]) {
    let uri = format!("/act/modules?verb={verb}&kind=action&exec=public{extra}");
    let mut b = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", mint("alice")))
        .header(header::CONTENT_TYPE, "application/wasm");
    b = b.header(header::CONTENT_LENGTH, wasm.len());
    let resp =
        crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::from(wasm.to_vec())).unwrap()).await.unwrap();
    let s = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(s, StatusCode::CREATED, "deploy {verb}: {}", String::from_utf8_lossy(&body));
}

/// Start a keyed run, wait until its verb holds a wasm permit (so it is past the claim and
/// executing), then drop the request future. The verb keeps running; the future is verifiably gone.
async fn start_and_drop(st: &Arc<AppState>, uri: &str, key: &str) -> Instant {
    let idle = st.wasm_limiter.available_permits();
    let started = Instant::now();
    let h = tokio::spawn(call(st, "POST", uri, Some(key), None, &format!("sleep:{RUN_MS}")));
    while st.wasm_limiter.available_permits() >= idle {
        assert!(started.elapsed() < DEADLINE, "the keyed verb never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    h.abort();
    assert!(h.await.unwrap_err().is_cancelled(), "the first request must be dropped while its verb runs");
    started
}

/// Retry until the key stops answering 409, returning that answer.
async fn retry_until_settled(st: &Arc<AppState>, uri: &str, key: &str) -> (StatusCode, String) {
    let t = Instant::now();
    loop {
        let (status, body) = call(st, "POST", uri, Some(key), None, "sleep:10").await;
        if status != StatusCode::CONFLICT {
            return (status, body);
        }
        assert!(t.elapsed() < DEADLINE, "the key never settled after the run ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn a_dropped_keyed_request_keeps_its_claim_while_the_verb_still_runs() {
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:drop", "&wall_ms=30000", &wasm).await;

    let started = start_and_drop(&st, "/act/idem:drop", "k-drop").await;
    // A second run would sleep RUN_MS again and answer 200; a held claim refuses it at once.
    let (status, body) = call(&st, "POST", "/act/idem:drop", Some("k-drop"), None, &format!("sleep:{RUN_MS}")).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a retry while the dropped request's verb still runs must be refused 409, not start a second execution: {body}"
    );
    assert!(body.contains("request-in-flight"), "restact_code request-in-flight: {body}");
    assert!(
        started.elapsed() < Duration::from_millis(RUN_MS),
        "the refusal came after the first run ended, so it proves nothing: {:?}",
        started.elapsed()
    );

    // Let the orphaned run finish so the blocking pool is idle when the test ends.
    retry_until_settled(&st, "/act/idem:drop", "k-drop").await;
}

/// Once the orphaned run has ended, its result is what the key replays: the run's commit is not
/// tied to the request that started it, so a retry never runs the side effect a second time.
async fn the_dropped_runs_result_is_replayed_once_the_verb_has_ended() {
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:settle", "&wall_ms=30000", &wasm).await;

    start_and_drop(&st, "/act/idem:settle", "k-settle").await;
    // The retry asks for sleep:10; a fresh run would answer slept:10, only a replay slept:RUN_MS.
    let (status, body) = retry_until_settled(&st, "/act/idem:settle", "k-settle").await;
    assert_eq!(status, StatusCode::OK, "after the first run ended the key must be usable: {body}");
    assert_eq!(body, format!("slept:{RUN_MS}"), "the retry must replay the dropped run's result, not run again");
}

/// Pin: a verb that ends in error releases its claim, so a retry with the same key runs.
async fn an_errored_run_releases_its_claim_and_a_retry_runs() {
    let Some(wasm) = clock() else { return };
    let st = state();
    // A wall limit far below the sleep ends the run in an error.
    deploy(&st, "idem:err", "&wall_ms=300", &wasm).await;

    let (status, body) = call(&st, "POST", "/act/idem:err", Some("k-err"), None, "sleep:3000").await;
    assert!(!status.is_success(), "the first run must end in error: {status} {body}");
    assert_ne!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = call(&st, "POST", "/act/idem:err", Some("k-err"), None, "sleep:10").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "slept:10"), "a released key runs again: {body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_keyed_runs_releases_cases() {
    crate::tests::test_support::run_async_cases!(
        a_dropped_keyed_request_keeps_its_claim_while_the_verb_still_runs,
        the_dropped_runs_result_is_replayed_once_the_verb_has_ended,
        an_errored_run_releases_its_claim_and_a_retry_runs,
    );
}

/// Pin: a successful run leaves its result behind and a retry replays it without running.
async fn a_successful_run_is_replayed_for_the_same_key_without_running() {
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:ok", "&wall_ms=30000", &wasm).await;

    let (status, body) = call(&st, "POST", "/act/idem:ok", Some("k-ok"), None, "sleep:10").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "slept:10"), "{body}");
    // A different body under the same key replays the first result; a re-run would sleep 1500 ms
    // and answer slept:1500.
    let t = Instant::now();
    let (status, body) = call(&st, "POST", "/act/idem:ok", Some("k-ok"), None, "sleep:1500").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "slept:10"), "replay of the stored result: {body}");
    assert!(t.elapsed() < Duration::from_millis(1000), "a replay runs no guest code: {:?}", t.elapsed());
}

// ---- the in-process cache never evicts a claim that is still held ----

mod bounded {
    use crate::shared_state::{IdemOutcome, InProcessSharedState, SharedState, MAX_IDEMPOTENCY_ENTRIES};

    fn refused(o: &IdemOutcome) -> bool {
        matches!(o, IdemOutcome::Saturated)
    }

    /// A flood of settled entries from other keys must not push out a victim's in-flight claim:
    /// its retry would claim the key afresh and run the side effect twice.
    fn a_pending_claim_survives_a_flood_of_other_entries() {
        let s = InProcessSharedState::new();
        assert!(matches!(s.idem_claim("victim"), IdemOutcome::Claimed));
        for i in 0..MAX_IDEMPOTENCY_ENTRIES * 2 {
            let k = format!("flood-{i}");
            assert!(matches!(s.idem_claim(&k), IdemOutcome::Claimed));
            s.idem_commit(&k, b"x".to_vec());
        }
        assert!(matches!(s.idem_claim("victim"), IdemOutcome::InProgress), "the in-flight claim was evicted");
    }

    /// A cache full of in-flight claims refuses a new claim (the HTTP layer answers 503) and keeps
    /// every held claim; settling or releasing one makes room again.
    fn a_cache_full_of_pending_claims_refuses_a_new_one() {
        let s = InProcessSharedState::new();
        for i in 0..MAX_IDEMPOTENCY_ENTRIES {
            assert!(matches!(s.idem_claim(&format!("held-{i}")), IdemOutcome::Claimed));
        }
        assert!(refused(&s.idem_claim("one-more")), "a claim past the cap of in-flight claims must be refused");
        assert!(matches!(s.idem_claim("held-0"), IdemOutcome::InProgress), "the oldest held claim was evicted");
        assert!(matches!(s.idem_claim("held-1"), IdemOutcome::InProgress));
        s.idem_release("held-1");
        assert!(matches!(s.idem_claim("one-more"), IdemOutcome::Claimed), "a released claim frees a slot");
    }

    /// Settled results stay best-effort: the oldest is evicted first.
    fn settled_entries_are_evicted_oldest_first() {
        let s = InProcessSharedState::new();
        for i in 0..=MAX_IDEMPOTENCY_ENTRIES {
            let k = format!("done-{i}");
            assert!(matches!(s.idem_claim(&k), IdemOutcome::Claimed));
            s.idem_commit(&k, b"x".to_vec());
        }
        assert!(matches!(s.idem_claim("done-1"), IdemOutcome::Replay(_)), "a newer settled entry is kept");
        assert!(matches!(s.idem_claim("done-0"), IdemOutcome::Claimed), "the oldest settled entry is evicted");
    }

    #[test]
    fn a_pending_claim_full_evicted_cases() {
        crate::tests::test_support::run_cases!(
            a_pending_claim_survives_a_flood_of_other_entries,
            a_cache_full_of_pending_claims_refuses_a_new_one,
            settled_entries_are_evicted_oldest_first,
        );
    }
}

// ---- one principal cannot fill the shared table with held claims ----

/// The per-principal ceiling on held claims: a quarter of the table, like the per-principal
/// wasm cap.
const PENDING_SUB_CAP: usize = crate::shared_state::MAX_IDEMPOTENCY_PENDING_PER_PRINCIPAL;

/// The cache key the invoke path builds: principal, route, key.
fn ck(principal: &str, i: impl std::fmt::Display) -> String {
    format!("{principal}\u{0}demo:run\u{0}k-{i}")
}

mod per_principal {
    use super::{ck, PENDING_SUB_CAP};
    use crate::shared_state::{IdemOutcome, InProcessSharedState, SharedState};

    /// A principal at its own share, as distinct from `Saturated` (the whole table full).
    fn principal_saturated(o: &IdemOutcome) -> bool {
        matches!(o, IdemOutcome::PrincipalSaturated)
    }

    fn fill(s: &InProcessSharedState, principal: &str) {
        for i in 0..PENDING_SUB_CAP {
            assert!(matches!(s.idem_claim(&ck(principal, i)), IdemOutcome::Claimed), "{principal} claim {i}");
        }
    }

    fn a_principal_at_its_pending_sub_cap_is_refused_a_new_claim() {
        let s = InProcessSharedState::new();
        fill(&s, "alice");
        assert!(
            principal_saturated(&s.idem_claim(&ck("alice", "one-more"))),
            "alice's claim past her sub-cap must be PrincipalSaturated"
        );
        assert!(matches!(s.idem_claim(&ck("alice", 0)), IdemOutcome::InProgress), "a held claim was evicted");
        s.idem_release(&ck("alice", 0));
        assert!(
            matches!(s.idem_claim(&ck("alice", "one-more")), IdemOutcome::Claimed),
            "a released claim frees alice's slot"
        );
    }

    /// The point of the sub-cap: one principal's held claims leave room for everyone else.
    fn another_principal_still_claims_while_one_is_at_its_sub_cap() {
        let s = InProcessSharedState::new();
        fill(&s, "alice");
        assert!(
            principal_saturated(&s.idem_claim(&ck("alice", "x"))),
            "alice must be at her cap for this to mean anything"
        );
        assert!(
            matches!(s.idem_claim(&ck("bob", 0)), IdemOutcome::Claimed),
            "bob was refused because of alice's claims"
        );
        // Each further principal is capped on its own too.
        fill(&s, "carol");
        fill(&s, "dave");
        for p in ["alice", "carol", "dave"] {
            assert!(principal_saturated(&s.idem_claim(&ck(p, "y"))), "{p}");
        }
    }

    #[test]
    fn a_principal_pending_still_cases() {
        crate::tests::test_support::run_cases!(
            a_principal_at_its_pending_sub_cap_is_refused_a_new_claim,
            another_principal_still_claims_while_one_is_at_its_sub_cap,
        );
    }

    /// A table full of OTHER principals' claims is the server-wide condition, not alice's share.
    fn a_table_full_of_other_principals_claims_is_saturated_not_principal_saturated() {
        let s = InProcessSharedState::new();
        for i in 0..crate::shared_state::MAX_IDEMPOTENCY_ENTRIES {
            // Spread over many principals so none is at its own share.
            assert!(matches!(s.idem_claim(&ck(&format!("p{}", i % 64), i)), IdemOutcome::Claimed), "claim {i}");
        }
        let o = s.idem_claim(&ck("alice", 0));
        assert!(
            matches!(o, IdemOutcome::Saturated),
            "a full table must answer Saturated (503), not the per-principal outcome"
        );
        assert!(!principal_saturated(&o));
    }

    /// Settled results are best-effort and evictable, so they do not count toward the held-claim cap.
    fn a_principals_done_entries_do_not_count_toward_its_pending_sub_cap() {
        let s = InProcessSharedState::new();
        for i in 0..PENDING_SUB_CAP * 2 {
            let k = ck("alice", format!("done-{i}"));
            assert!(matches!(s.idem_claim(&k), IdemOutcome::Claimed), "done {i}");
            s.idem_commit(&k, b"x".to_vec());
        }
        // Her full sub-cap of held claims still fits beside her settled entries.
        fill(&s, "alice");
        assert!(
            matches!(s.idem_claim(&ck("alice", "done-0")), IdemOutcome::Replay(_)),
            "a settled entry was evicted by held claims below the cap"
        );
    }

    #[test]
    fn a_table_full_done_cases() {
        crate::tests::test_support::run_cases!(
            a_table_full_of_other_principals_claims_is_saturated_not_principal_saturated,
            a_principals_done_entries_do_not_count_toward_its_pending_sub_cap,
        );
    }
}

/// End to end: one principal's held claims get it 429 quota, and another principal's keyed call runs.
async fn one_principal_at_its_held_claim_cap_does_not_block_another_principals_keyed_call() {
    use crate::shared_state::IdemOutcome;
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:subcap", "&wall_ms=30000", &wasm).await;
    for i in 0..PENDING_SUB_CAP {
        assert!(matches!(st.shared.idem_claim(&format!("alice\u{0}idem:subcap\u{0}held-{i}")), IdemOutcome::Claimed));
    }
    let req = Request::builder()
        .method("POST")
        .uri("/act/idem:subcap")
        .header(header::AUTHORIZATION, format!("Bearer {}", mint("alice")))
        .header("idempotency-key", "k-alice")
        .body(Body::from("sleep:10"))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let (status, retry_after) = (resp.status(), resp.headers().get(header::RETRY_AFTER).map(|v| v.as_bytes().to_vec()));
    let body = String::from_utf8_lossy(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).to_string();
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "alice is past her own held-claim share, not the whole table: {body}"
    );
    assert!(body.contains("quota"), "problem type quota: {body}");
    assert_eq!(retry_after.as_deref(), Some(&b"1"[..]), "Retry-After: 1");
    assert!(
        matches!(st.shared.idem_claim("alice\u{0}idem:subcap\u{0}held-0"), IdemOutcome::InProgress),
        "a held claim was evicted"
    );

    let (status, body) = call_as(&st, "bob", "POST", "/act/idem:subcap", Some("k-bob"), "sleep:10").await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, "slept:10"),
        "bob must not be refused because of alice's claims: {body}"
    );
}

/// End to end: with the cache full of held claims a keyed call is refused 503, not run.
async fn a_keyed_call_is_refused_503_while_the_cache_is_full_of_held_claims() {
    use crate::shared_state::{IdemOutcome, MAX_IDEMPOTENCY_ENTRIES};
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:full", "&wall_ms=30000", &wasm).await;
    for i in 0..MAX_IDEMPOTENCY_ENTRIES {
        assert!(matches!(st.shared.idem_claim(&format!("held-{i}")), IdemOutcome::Claimed));
    }
    let (status, body) = call(&st, "POST", "/act/idem:full", Some("k-new"), None, "sleep:10").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(matches!(st.shared.idem_claim("held-0"), IdemOutcome::InProgress), "a held claim was evicted");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_successful_replayed_held_call_cases() {
    crate::tests::test_support::run_async_cases!(
        a_successful_run_is_replayed_for_the_same_key_without_running,
        one_principal_at_its_held_claim_cap_does_not_block_another_principals_keyed_call,
        a_keyed_call_is_refused_503_while_the_cache_is_full_of_held_claims,
    );
}

// ---- one principal's churn cannot evict another principal's settled results ----

/// Settled results one principal holds in these tests: below every reasonable per-principal
/// share (a quarter of the table is 256), so "under its own share" holds for any design.
const VICTIM_DONE: usize = 64;

mod cross_principal {
    use super::{ck, VICTIM_DONE};
    use crate::shared_state::{IdemOutcome, InProcessSharedState, SharedState, MAX_IDEMPOTENCY_ENTRIES};

    fn settle(s: &InProcessSharedState, principal: &str, i: impl std::fmt::Display + Copy) {
        let k = ck(principal, i);
        assert!(matches!(s.idem_claim(&k), IdemOutcome::Claimed), "{principal} claim {i}");
        s.idem_commit(&k, format!("{principal}-{i}").into_bytes());
    }

    fn replays(s: &InProcessSharedState, principal: &str, i: impl std::fmt::Display + Copy) -> bool {
        // A miss claims the key, which on a full table evicts one entry; the release then frees
        // the slot, so a miss costs at most one extra eviction, once.
        match s.idem_claim(&ck(principal, i)) {
            IdemOutcome::Replay(_) => true,
            IdemOutcome::Claimed => {
                s.idem_release(&ck(principal, i));
                false
            }
            _ => false,
        }
    }

    /// The vulnerability: A's flood of new keys evicts B's settled results.
    fn one_principals_flood_does_not_evict_another_principals_settled_results() {
        let s = InProcessSharedState::new();
        for i in 0..VICTIM_DONE {
            settle(&s, "bob", i);
        }
        for i in 0..MAX_IDEMPOTENCY_ENTRIES * 3 {
            settle(&s, "alice", i);
        }
        let lost: Vec<usize> = (0..VICTIM_DONE).filter(|i| !replays(&s, "bob", i)).collect();
        assert!(
            lost.is_empty(),
            "alice evicted {} of bob's settled results (first lost: {:?})",
            lost.len(),
            lost.first()
        );
        match s.idem_claim(&ck("bob", 0)) {
            IdemOutcome::Replay(b) => assert_eq!(b, b"bob-0", "the replay must be bob's own bytes"),
            _ => panic!("bob's oldest result is gone"),
        }
    }

    /// Eviction stays best-effort for the flooder itself: A's oldest go first, A's newest stay.
    fn the_flooding_principals_own_oldest_results_are_evicted_first() {
        let s = InProcessSharedState::new();
        for i in 0..VICTIM_DONE {
            settle(&s, "bob", i);
        }
        let n = MAX_IDEMPOTENCY_ENTRIES * 2;
        for i in 0..n {
            settle(&s, "alice", i);
        }
        assert!(replays(&s, "alice", n - 1), "alice's newest result must be kept");
        // Probe oldest to newest; a miss claims then releases its key, which only frees a slot.
        let kept: Vec<usize> = (0..n).filter(|&i| replays(&s, "alice", i)).collect();
        assert!(!kept.is_empty() && kept.len() < n, "alice keeps some but not all of {n} results: kept {}", kept.len());
        let first_kept = *kept.first().unwrap();
        assert!(
            kept.iter().all(|&i| i >= first_kept) && kept.len() == n - first_kept,
            "alice's retained results must be her newest contiguous run (oldest evicted first)"
        );
        assert!(!replays(&s, "alice", 0), "alice's oldest result must be evicted");
    }

    /// The flooder is not starved either: it keeps a window of its own newest results at least
    /// as large as the victim's, not a sliver.
    fn a_flooding_principal_still_keeps_at_least_the_victim_sized_window() {
        let s = InProcessSharedState::new();
        for i in 0..VICTIM_DONE {
            settle(&s, "bob", i);
        }
        let n = MAX_IDEMPOTENCY_ENTRIES * 2;
        for i in 0..n {
            settle(&s, "alice", i);
        }
        let recent = (n - VICTIM_DONE..n).filter(|&i| replays(&s, "alice", i)).count();
        assert_eq!(recent, VICTIM_DONE, "alice's own newest {VICTIM_DONE} results must replay");
    }

    #[test]
    fn one_principals_flood_oldest_principal_cases() {
        crate::tests::test_support::run_cases!(
            one_principals_flood_does_not_evict_another_principals_settled_results,
            the_flooding_principals_own_oldest_results_are_evicted_first,
            a_flooding_principal_still_keeps_at_least_the_victim_sized_window,
        );
    }

    /// Several principals under their share each keep everything while one floods.
    fn many_principals_under_their_share_all_survive_one_flood() {
        let s = InProcessSharedState::new();
        let others = ["bob", "carol", "dave"];
        for p in others {
            for i in 0..VICTIM_DONE {
                settle(&s, p, i);
            }
        }
        for i in 0..MAX_IDEMPOTENCY_ENTRIES * 3 {
            settle(&s, "alice", i);
        }
        for p in others {
            let lost = (0..VICTIM_DONE).filter(|&i| !replays(&s, p, i)).count();
            assert_eq!(lost, 0, "{p} lost {lost} settled results to alice's flood");
        }
    }

    /// Every principal at an equal share, then a newcomer: the newcomer is stored (settled entries
    /// are evictable, so this is never Saturated) and costs one existing entry. DESIGN-DEPENDENT:
    /// which principal pays is not asserted. Probing a missing key on a full table evicts one more
    /// entry, so a single real loss shows as one or two misses.
    fn a_new_principal_is_stored_when_every_principal_is_at_its_share() {
        let s = InProcessSharedState::new();
        let share = MAX_IDEMPOTENCY_ENTRIES / 4;
        let ps = ["p0", "p1", "p2", "p3"];
        for p in ps {
            for i in 0..share {
                settle(&s, p, i);
            }
        }
        let k = ck("newcomer", 0);
        let o = s.idem_claim(&k);
        assert!(matches!(o, IdemOutcome::Claimed), "a settled-only table must make room for a newcomer, not refuse it");
        s.idem_commit(&k, b"new".to_vec());
        assert!(matches!(s.idem_claim(&k), IdemOutcome::Replay(_)), "the newcomer's result must be stored");
        let misses: usize = ps.iter().map(|p| (0..share).filter(|&i| !replays(&s, p, i)).count()).sum();
        assert!(misses >= 1, "the table was full, so the newcomer must have displaced an entry");
        assert!(
            misses <= 2,
            "one newcomer must cost one entry (two misses allow for the probe's own eviction), got {misses}"
        );
    }

    /// Boundary: a principal holding a quarter of the table (the per-principal in-flight ceiling)
    /// keeps all of it while another principal churns. DESIGN-DEPENDENT: assumes the share is at
    /// least a quarter.
    fn a_principal_exactly_at_a_quarter_share_keeps_all_of_it() {
        let s = InProcessSharedState::new();
        let share = MAX_IDEMPOTENCY_ENTRIES / 4;
        for i in 0..share {
            settle(&s, "bob", i);
        }
        for i in 0..MAX_IDEMPOTENCY_ENTRIES * 3 {
            settle(&s, "alice", i);
        }
        let lost = (0..share).filter(|&i| !replays(&s, "bob", i)).count();
        assert_eq!(lost, 0, "bob, at a quarter of the table, lost {lost} settled results to alice");
    }

    #[test]
    fn many_principals_under_principal_exactly_cases() {
        crate::tests::test_support::run_cases!(
            many_principals_under_their_share_all_survive_one_flood,
            a_new_principal_is_stored_when_every_principal_is_at_its_share,
            a_principal_exactly_at_a_quarter_share_keeps_all_of_it,
        );
    }

    /// A lone principal may use the whole table: a hard per-principal limit is not the design.
    fn a_lone_principal_keeps_a_full_table_of_settled_results() {
        let s = InProcessSharedState::new();
        for i in 0..MAX_IDEMPOTENCY_ENTRIES {
            settle(&s, "alice", i);
        }
        let lost = (0..MAX_IDEMPOTENCY_ENTRIES).filter(|&i| !replays(&s, "alice", i)).count();
        assert_eq!(lost, 0, "a lone principal lost {lost} of a full table of its own results");
    }

    /// A held claim is never a victim, even when it is its owner's oldest entry and the owner is
    /// the largest holder.
    fn a_held_claim_survives_its_owners_own_churn() {
        let s = InProcessSharedState::new();
        assert!(matches!(s.idem_claim(&ck("alice", "held")), IdemOutcome::Claimed));
        for i in 0..MAX_IDEMPOTENCY_ENTRIES * 2 {
            settle(&s, "alice", i);
        }
        assert!(
            matches!(s.idem_claim(&ck("alice", "held")), IdemOutcome::InProgress),
            "alice's held claim was evicted"
        );
    }

    /// A principal's held (Pending) claims on a full table must not evict another principal's
    /// settled results: the slot comes from the largest holder, here the claimant.
    fn one_principals_held_claims_do_not_evict_another_principals_settled_results() {
        let s = InProcessSharedState::new();
        for i in 0..VICTIM_DONE {
            settle(&s, "bob", i);
        }
        // Fill the table with alice's settled entries, then hold claims up to her sub-cap.
        for i in 0..MAX_IDEMPOTENCY_ENTRIES {
            settle(&s, "alice", i);
        }
        for i in 0..crate::shared_state::MAX_IDEMPOTENCY_PENDING_PER_PRINCIPAL {
            let o = s.idem_claim(&ck("alice", format!("held-{i}")));
            assert!(matches!(o, IdemOutcome::Claimed), "alice held claim {i}");
        }
        let lost = (0..VICTIM_DONE).filter(|&i| !replays(&s, "bob", i)).count();
        assert_eq!(lost, 0, "alice's held claims evicted {lost} of bob's settled results");
    }

    #[test]
    fn a_lone_principal_claim_held_cases() {
        crate::tests::test_support::run_cases!(
            a_lone_principal_keeps_a_full_table_of_settled_results,
            a_held_claim_survives_its_owners_own_churn,
            one_principals_held_claims_do_not_evict_another_principals_settled_results,
        );
    }
}

/// End to end: B's stored result still replays after A's churn, so B's retry runs no second time.
async fn a_victims_retry_replays_after_another_principal_floods_the_cache() {
    use crate::shared_state::{IdemOutcome, MAX_IDEMPOTENCY_ENTRIES};
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:churn", "&wall_ms=30000", &wasm).await;

    let (status, body) = call_as(&st, "bob", "POST", "/act/idem:churn", Some("k-bob"), "sleep:10").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "slept:10"), "{body}");

    for i in 0..MAX_IDEMPOTENCY_ENTRIES * 2 {
        let k = format!("alice\u{0}idem:churn\u{0}flood-{i}");
        assert!(matches!(st.shared.idem_claim(&k), IdemOutcome::Claimed), "flood {i}");
        st.shared.idem_commit(&k, b"x".to_vec());
    }

    // A re-run would sleep 1500 ms and answer slept:1500.
    let t = Instant::now();
    let (status, body) = call_as(&st, "bob", "POST", "/act/idem:churn", Some("k-bob"), "sleep:1500").await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, "slept:10"),
        "bob's retry must replay his stored result: {body}"
    );
    assert!(t.elapsed() < Duration::from_millis(1000), "a replay runs no guest code: {:?}", t.elapsed());
}

/// Anonymous callers under auth: their keyed calls store nothing (the key is ignored), so a flood
/// of them cannot touch an authenticated principal's results. It guards the design.
async fn anonymous_keyed_calls_under_auth_store_nothing_and_evict_nothing() {
    use crate::shared_state::IdemOutcome;
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:anon", "&wall_ms=30000", &wasm).await;

    let (status, body) = call_as(&st, "bob", "POST", "/act/idem:anon", Some("k-bob"), "sleep:10").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "slept:10"), "{body}");

    for i in 0..8 {
        let req = Request::builder()
            .method("POST")
            .uri("/act/idem:anon")
            .header("idempotency-key", format!("anon-{i}"))
            .body(Body::from("sleep:10"))
            .unwrap();
        let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "anonymous public action call {i}");
    }
    for i in 0..8 {
        let k = format!("anonymous\u{0}idem:anon\u{0}anon-{i}");
        assert!(
            matches!(st.shared.idem_claim(&k), IdemOutcome::Claimed),
            "an anonymous keyed call must store no entry (key {i})"
        );
        st.shared.idem_release(&k);
    }
    assert!(
        matches!(st.shared.idem_claim("bob\u{0}idem:anon\u{0}k-bob"), IdemOutcome::Replay(_)),
        "bob's result is intact"
    );
}

// ---- the async operations table: one principal's churn cannot evict another's ----

/// End to end through `respond-async` and the poll route: bob's settled operation still polls after
/// alice fills the table with her own.
async fn a_victims_settled_operation_still_polls_after_another_principal_floods_the_table() {
    use crate::shared_state::{OpCreate, MAX_OPERATIONS};
    let Some(wasm) = clock() else { return };
    let st = state();
    deploy(&st, "idem:ops", "&wall_ms=30000", &wasm).await;

    let req = Request::builder()
        .method("POST")
        .uri("/act/idem:ops")
        .header(header::AUTHORIZATION, format!("Bearer {}", mint("bob")))
        .header("prefer", "respond-async")
        .body(Body::from("sleep:10"))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED, "respond-async start");
    let v: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
    let id = v["name"].as_str().expect("name").strip_prefix("operations/").expect("operations/ prefix").to_string();

    let deadline = Instant::now() + DEADLINE;
    loop {
        let (status, body) = call_get(&st, "bob", &format!("/operations/{id}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if body.contains("\"done\":true") {
            break;
        }
        assert!(Instant::now() < deadline, "bob's operation never finished");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    for _ in 0..MAX_OPERATIONS * 2 {
        let OpCreate::Created(op) = st.shared.op_create("alice") else { panic!("alice's operation refused") };
        st.shared.op_settle(&op, Ok(b"x".to_vec()));
    }

    let (status, body) = call_get(&st, "bob", &format!("/operations/{id}")).await;
    assert_eq!(status, StatusCode::OK, "bob's settled operation was evicted by alice's churn: {body}");
    assert!(body.contains("\"done\":true"), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_victims_retry_calls_settled_cases() {
    crate::tests::test_support::run_async_cases!(
        a_victims_retry_replays_after_another_principal_floods_the_cache,
        anonymous_keyed_calls_under_auth_store_nothing_and_evict_nothing,
        a_victims_settled_operation_still_polls_after_another_principal_floods_the_table,
    );
}

async fn call_get(st: &Arc<AppState>, who: &str, uri: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", mint(who)))
        .body(Body::empty())
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

// ---- the Idempotency-Key header is capped at 255 bytes, refused before any idempotency work ----

mod key_cap {
    use super::*;
    use crate::shared_state::{IdemOutcome, MAX_IDEMPOTENCY_ENTRIES};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const LIMIT: usize = 255;

    /// A keyed action backed by a native counter, so a refused request is provably not run.
    fn counting_state() -> (Arc<AppState>, Arc<AtomicUsize>) {
        let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
        let runs = Arc::new(AtomicUsize::new(0));
        let spec = crate::wasm_exec::NativeVerbSpec::new(
            crate::wasm_exec::VerbKind::Action,
            crate::policy::Policy::default_for("anonymous"),
        );
        let c = runs.clone();
        let h: crate::wasm_exec::NativeHandler =
            Arc::new(move |_| Ok(format!("run-{}", c.fetch_add(1, Ordering::SeqCst)).into_bytes()));
        exec.register_native_verb("idem:cap", spec, h);
        (crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default()), runs)
    }

    async fn post(st: &Arc<AppState>, who: &str, key: &[u8]) -> (StatusCode, String) {
        post_with(st, Some(who), key, &[]).await
    }

    /// `who: None` sends no credential (an anonymous caller under configured auth).
    async fn post_with(
        st: &Arc<AppState>,
        who: Option<&str>,
        key: &[u8],
        extra: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let mut b = Request::builder()
            .method("POST")
            .uri("/act/idem:cap")
            .header("idempotency-key", header::HeaderValue::from_bytes(key).unwrap());
        if let Some(who) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {}", mint(who)));
        }
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let resp = crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    fn assert_refused(status: StatusCode, body: &str) {
        assert_eq!(status, StatusCode::BAD_REQUEST, "an over-long key must be refused 400: {body}");
        assert!(body.contains("invalid-input"), "problem type invalid-input: {body}");
        assert!(body.to_lowercase().contains("idempotency-key"), "the message must name the header: {body}");
    }

    fn ck(who: &str, key: &str) -> String {
        format!("{who}\u{0}idem:cap\u{0}{key}")
    }

    async fn a_key_of_exactly_255_bytes_is_accepted_and_replays() {
        let (st, runs) = counting_state();
        let key = "k".repeat(LIMIT);
        let (s1, b1) = post(&st, "alice", key.as_bytes()).await;
        assert_eq!((s1, b1.as_str()), (StatusCode::OK, "run-0"), "{b1}");
        let (s2, b2) = post(&st, "alice", key.as_bytes()).await;
        assert_eq!((s2, b2.as_str()), (StatusCode::OK, "run-0"), "the 255-byte key must still replay: {b2}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    async fn a_key_of_256_bytes_is_refused_and_the_verb_does_not_run() {
        let (st, runs) = counting_state();
        let (s, b) = post(&st, "alice", "k".repeat(LIMIT + 1).as_bytes()).await;
        assert_refused(s, &b);
        assert_eq!(runs.load(Ordering::SeqCst), 0, "the verb ran for a refused request");
        // Positive control: the same request with a 255-byte key runs.
        let (s, b) = post(&st, "alice", "k".repeat(LIMIT).as_bytes()).await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"), "{b}");
    }

    async fn a_repeated_key_field_is_refused_and_the_verb_does_not_run() {
        let (st, runs) = counting_state();
        let (s, b) = post_with(&st, Some("alice"), b"k-1", &[("idempotency-key", "k-2")]).await;
        assert_refused(s, &b);
        let (s, b) =
            post_with(&st, Some("alice"), b"k-1", &[("idempotency-key", "k-1"), ("prefer", "respond-async")]).await;
        assert_refused(s, &b);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(
            matches!(st.shared.idem_claim(&ck("alice", "k-1")), IdemOutcome::Claimed),
            "a refused request left a claim"
        );
    }

    async fn the_cap_counts_bytes_not_characters() {
        let (st, runs) = counting_state();
        // 128 two-byte characters is 128 chars but 256 bytes.
        let over = "\u{e9}".repeat(128);
        assert_eq!(over.len(), LIMIT + 1);
        let (s, b) = post(&st, "alice", over.as_bytes()).await;
        assert_refused(s, &b);
        assert!(b.contains("longer than 255 bytes"), "the length rule, not the character rule, must refuse it: {b}");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        // Positive control: an ASCII key of exactly 255 bytes is within the limit (a multibyte key is
        // refused for its characters, not its length).
        let at = "k".repeat(LIMIT);
        let (s, b) = post(&st, "alice", at.as_bytes()).await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"), "a 255-byte key is within the limit: {b}");
    }

    #[test]
    fn a_key_exactly_bytes_field_counts_cases() {
        crate::tests::test_support::run_isolated_async_cases!(
            unpaused;
            a_key_of_exactly_255_bytes_is_accepted_and_replays,
            a_key_of_256_bytes_is_refused_and_the_verb_does_not_run,
            a_repeated_key_field_is_refused_and_the_verb_does_not_run,
            the_cap_counts_bytes_not_characters,
        );
    }

    async fn a_refused_key_leaves_no_claim_and_evicts_nothing() {
        let (st, runs) = counting_state();
        // A full table of settled results from another principal: a claim would evict the oldest.
        for i in 0..MAX_IDEMPOTENCY_ENTRIES {
            let k = ck("bob", &format!("done-{i}"));
            assert!(matches!(st.shared.idem_claim(&k), IdemOutcome::Claimed));
            st.shared.idem_commit(&k, b"bob-result".to_vec());
        }
        let long = "k".repeat(LIMIT + 1);
        let (s, b) = post(&st, "alice", long.as_bytes()).await;
        assert_refused(s, &b);
        assert!(
            matches!(st.shared.idem_claim(&ck("bob", "done-0")), IdemOutcome::Replay(_)),
            "the refused request evicted bob's oldest stored result"
        );
        assert!(
            matches!(st.shared.idem_claim(&ck("alice", &long)), IdemOutcome::Claimed),
            "the refused request left a claim behind"
        );
        st.shared.idem_release(&ck("alice", &long));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    /// Control for the test above, on a fresh full table with no probe claims: a real claim evicts.
    async fn a_255_byte_key_on_a_full_table_does_evict_the_oldest_settled_result() {
        let (st, runs) = counting_state();
        for i in 0..MAX_IDEMPOTENCY_ENTRIES {
            let k = ck("bob", &format!("done-{i}"));
            assert!(matches!(st.shared.idem_claim(&k), IdemOutcome::Claimed));
            st.shared.idem_commit(&k, b"bob-result".to_vec());
        }
        let (s, b) = post(&st, "alice", "k".repeat(LIMIT).as_bytes()).await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"), "{b}");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(
            matches!(st.shared.idem_claim(&ck("bob", "done-0")), IdemOutcome::Claimed),
            "a real claim on a full table evicts the oldest settled entry"
        );
    }

    async fn an_over_long_key_is_refused_in_async_mode_and_starts_no_operation() {
        let (st, runs) = counting_state();
        let pref = [("prefer", "respond-async")];
        let (s, b) = post_with(&st, Some("alice"), "k".repeat(LIMIT + 1).as_bytes(), &pref).await;
        assert_refused(s, &b);
        let (s, b) = call_get(&st, "alice", "/operations").await;
        assert_eq!(s, StatusCode::OK, "{b}");
        assert!(!b.contains("operations/"), "a refused async request created an operation: {b}");
        assert_eq!(runs.load(Ordering::SeqCst), 0, "the action ran");
        // Positive control: the 255-byte key with the same Prefer starts an operation.
        let (s, b) = post_with(&st, Some("alice"), "k".repeat(LIMIT).as_bytes(), &pref).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{b}");
        // The listing can see an operation: exactly one entry now.
        let (_, b) = call_get(&st, "alice", "/operations").await;
        assert_eq!(b.matches("operations/").count(), 1, "the control's operation must be listed: {b}");
    }

    async fn an_anonymous_caller_under_auth_is_refused_for_an_over_long_key() {
        let (st, runs) = counting_state();
        let (s, b) = post_with(&st, None, "k".repeat(LIMIT + 1).as_bytes(), &[]).await;
        assert_refused(s, &b);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        // Positive control: a 255-byte key from an anonymous caller is ignored and the action runs.
        let (s, b) = post_with(&st, None, "k".repeat(LIMIT).as_bytes(), &[]).await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"), "{b}");
    }

    #[test]
    fn a_refused_leaves_byte_long_caller_cases() {
        crate::tests::test_support::run_isolated_async_cases!(
            unpaused;
            a_refused_key_leaves_no_claim_and_evicts_nothing,
            a_255_byte_key_on_a_full_table_does_evict_the_oldest_settled_result,
            an_over_long_key_is_refused_in_async_mode_and_starts_no_operation,
            an_anonymous_caller_under_auth_is_refused_for_an_over_long_key,
        );
    }

    /// A key that is not visible ASCII is not a valid Structured Field String, so it is refused rather
    /// than dropped (a dropped key lets the client's retry run the action twice).
    async fn a_key_that_is_not_ascii_is_refused_and_the_verb_does_not_run() {
        let (st, runs) = counting_state();
        let cases: [(&str, &[u8]); 3] =
            [("utf-8", "caf\u{e9}-1".as_bytes()), ("obs-text byte", b"k\xe9y-1"), ("tab", b"k\ty-1")];
        for (what, key) in cases {
            let (s, b) = post(&st, "alice", key).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "a {what} key must be refused 400, not ignored: {b}");
            assert!(b.contains("invalid-input"), "{what}: problem type invalid-input: {b}");
            assert!(b.to_lowercase().contains("idempotency-key"), "{what}: the message must name the header: {b}");
        }
        assert_eq!(runs.load(Ordering::SeqCst), 0, "the verb ran for a refused request");
        // Positive control: a visible-ASCII key runs and replays.
        let (s, b) = post(&st, "alice", b"plain-1").await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"), "{b}");
    }

    async fn a_refused_non_ascii_key_leaves_no_claim_and_a_repeat_is_refused_again() {
        let (st, runs) = counting_state();
        let key = "caf\u{e9}";
        for _ in 0..2 {
            let (s, b) = post(&st, "alice", key.as_bytes()).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
        }
        assert!(
            matches!(st.shared.idem_claim(&ck("alice", key)), IdemOutcome::Claimed),
            "the refused request left a claim behind"
        );
        st.shared.idem_release(&ck("alice", key));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    async fn a_non_ascii_key_is_refused_in_async_mode_and_starts_no_operation() {
        let (st, runs) = counting_state();
        let (s, b) = post_with(&st, Some("alice"), "caf\u{e9}".as_bytes(), &[("prefer", "respond-async")]).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
        assert!(b.contains("invalid-input") && b.to_lowercase().contains("idempotency-key"), "{b}");
        let (_, l) = call_get(&st, "alice", "/operations").await;
        assert!(!l.contains("operations/"), "a refused async request created an operation: {l}");
        assert_eq!(runs.load(Ordering::SeqCst), 0, "the action ran");
    }

    async fn an_anonymous_caller_under_auth_is_refused_for_a_non_ascii_key() {
        let (st, runs) = counting_state();
        let (s, b) = post_with(&st, None, "caf\u{e9}".as_bytes(), &[]).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
        assert!(b.contains("invalid-input"), "{b}");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_key_ascii_leaves_refused_caller_cases() {
        crate::tests::test_support::run_isolated_async_cases!(
            unpaused;
            a_key_that_is_not_ascii_is_refused_and_the_verb_does_not_run,
            a_refused_non_ascii_key_leaves_no_claim_and_a_repeat_is_refused_again,
            a_non_ascii_key_is_refused_in_async_mode_and_starts_no_operation,
            an_anonymous_caller_under_auth_is_refused_for_a_non_ascii_key,
        );
    }
}

// ---- a respond-async POST honors Idempotency-Key like the synchronous path ----

mod async_key {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Two keyed-action routes backed by a native counter that parks briefly, so the operation stays
    /// in flight while a repeat arrives.
    fn counting_state() -> (Arc<AppState>, Arc<AtomicUsize>) {
        let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
        let runs = Arc::new(AtomicUsize::new(0));
        for route in ["idem:a", "idem:b"] {
            let spec = crate::wasm_exec::NativeVerbSpec::new(
                crate::wasm_exec::VerbKind::Action,
                crate::policy::Policy::default_for("anonymous"),
            );
            let c = runs.clone();
            let h: crate::wasm_exec::NativeHandler = Arc::new(move |_| {
                std::thread::sleep(Duration::from_millis(300));
                Ok(format!("run-{}", c.fetch_add(1, Ordering::SeqCst)).into_bytes())
            });
            exec.register_native_verb(route, spec, h);
        }
        (crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default()), runs)
    }

    /// (status, Location, body) of an async POST.
    async fn post_async(
        st: &Arc<AppState>,
        who: &str,
        route: &str,
        key: Option<&str>,
    ) -> (StatusCode, Option<String>, String) {
        let mut b = Request::builder()
            .method("POST")
            .uri(format!("/act/{route}"))
            .header("prefer", "respond-async")
            .header(header::AUTHORIZATION, format!("Bearer {}", mint(who)));
        if let Some(k) = key {
            b = b.header("idempotency-key", k);
        }
        let resp = crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        let status = resp.status();
        let loc = resp.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).map(String::from);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, loc, String::from_utf8_lossy(&bytes).to_string())
    }

    async fn op_count(st: &Arc<AppState>, who: &str) -> usize {
        let (s, b) = call_get(st, who, "/operations").await;
        assert_eq!(s, StatusCode::OK, "{b}");
        b.matches("operations/").count()
    }

    async fn settled(st: &Arc<AppState>, who: &str, loc: &str) {
        let t = Instant::now();
        loop {
            let (s, b) = call_get(st, who, loc).await;
            assert_eq!(s, StatusCode::OK, "{b}");
            if b.contains("\"done\":true") {
                return;
            }
            assert!(t.elapsed() < DEADLINE, "the operation never settled: {b}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn a_repeat_with_the_same_key_returns_the_original_202_and_starts_no_second_operation() {
        let (st, runs) = counting_state();
        let (s1, l1, b1) = post_async(&st, "alice", "idem:a", Some("ak-1")).await;
        assert_eq!(s1, StatusCode::ACCEPTED, "{b1}");
        let l1 = l1.expect("Location on the 202");
        // Repeat while the first is still running, then once it has settled: both replay the original.
        let (s2, l2, b2) = post_async(&st, "alice", "idem:a", Some("ak-1")).await;
        assert_eq!(
            (s2, l2.as_deref(), b2.as_str()),
            (StatusCode::ACCEPTED, Some(l1.as_str()), b1.as_str()),
            "in-flight repeat must replay the original 202"
        );
        settled(&st, "alice", &l1).await;
        let (s3, l3, b3) = post_async(&st, "alice", "idem:a", Some("ak-1")).await;
        assert_eq!(
            (s3, l3.as_deref(), b3.as_str()),
            (StatusCode::ACCEPTED, Some(l1.as_str()), b1.as_str()),
            "a settled repeat must replay the original 202"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the repeat started a second run");
        assert_eq!(op_count(&st, "alice").await, 1, "the repeat created a second operation");
    }

    async fn concurrent_repeats_start_exactly_one_operation() {
        let (st, runs) = counting_state();
        let mut hs = Vec::new();
        for _ in 0..8 {
            let st = st.clone();
            hs.push(tokio::spawn(async move { post_async(&st, "alice", "idem:a", Some("ak-race")).await }));
        }
        let mut locs = std::collections::BTreeSet::new();
        for h in hs {
            let (s, l, b) = h.await.unwrap();
            // The winner is 202; a loser replays the 202 or is refused 409 while the claim is pending.
            assert!(s == StatusCode::ACCEPTED || s == StatusCode::CONFLICT, "{s}: {b}");
            if s == StatusCode::ACCEPTED {
                locs.insert(l.expect("Location on a 202"));
            }
        }
        assert_eq!(locs.len(), 1, "concurrent repeats must name one operation: {locs:?}");
        settled(&st, "alice", locs.iter().next().unwrap()).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1, "a concurrent repeat started a second run");
        assert_eq!(op_count(&st, "alice").await, 1);
    }

    async fn the_same_key_on_another_route_or_for_another_caller_is_a_different_key() {
        let (st, runs) = counting_state();
        let (s, la, _) = post_async(&st, "alice", "idem:a", Some("ak-2")).await;
        assert_eq!(s, StatusCode::ACCEPTED);
        let (s, lb, _) = post_async(&st, "alice", "idem:b", Some("ak-2")).await;
        assert_eq!(s, StatusCode::ACCEPTED);
        let (s, lbob, _) = post_async(&st, "bob", "idem:a", Some("ak-2")).await;
        assert_eq!(s, StatusCode::ACCEPTED);
        assert!(
            la != lb && la != lbob && lb != lbob,
            "each (caller, route) pair gets its own operation: {la:?} {lb:?} {lbob:?}"
        );
        settled(&st, "alice", la.as_deref().unwrap()).await;
        settled(&st, "alice", lb.as_deref().unwrap()).await;
        settled(&st, "bob", lbob.as_deref().unwrap()).await;
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    }

    /// Without a key, two async POSTs are two operations (the key is what makes a repeat a replay).
    async fn without_a_key_each_async_post_starts_its_own_operation() {
        let (st, runs) = counting_state();
        let (_, l1, _) = post_async(&st, "alice", "idem:a", None).await;
        let (_, l2, _) = post_async(&st, "alice", "idem:a", None).await;
        assert_ne!(l1, l2);
        settled(&st, "alice", l1.as_deref().unwrap()).await;
        settled(&st, "alice", l2.as_deref().unwrap()).await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_repeat_same_start_another_cases() {
        crate::tests::test_support::run_isolated_async_cases!(
            unpaused;
            a_repeat_with_the_same_key_returns_the_original_202_and_starts_no_second_operation,
            concurrent_repeats_start_exactly_one_operation,
            the_same_key_on_another_route_or_for_another_caller_is_a_different_key,
            without_a_key_each_async_post_starts_its_own_operation,
        );
    }

    /// The key's scope is (caller, route, key) whatever the mode: a key settled by a synchronous call
    /// replays its result to a `respond-async` request, and a key settled by an async start replays
    /// the 202 to a synchronous one.
    async fn a_key_is_shared_by_both_modes() {
        let (st, runs) = counting_state();
        let (s, b) = call_as(&st, "alice", "POST", "/act/idem:a", Some("sh-1"), "").await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"));
        let (s, _, b) = post_async(&st, "alice", "idem:a", Some("sh-1")).await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"), "an async request must replay the sync result");
        let (s, l, b1) = post_async(&st, "alice", "idem:b", Some("sh-2")).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{b1}");
        let (s, b2) = call_as(&st, "alice", "POST", "/act/idem:b", Some("sh-2"), "").await;
        assert_eq!((s, b2.as_str()), (StatusCode::ACCEPTED, b1.as_str()), "a sync request must replay the 202");
        settled(&st, "alice", l.as_deref().unwrap()).await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// A keyed async start refused for capacity frees its claim: the retry with the same key is
    /// admitted rather than answered 409 behind a claim nothing will ever settle.
    async fn a_keyed_async_start_refused_for_capacity_frees_its_claim() {
        let (st, runs) = counting_state();
        let mut ids = Vec::new();
        while let crate::shared_state::OpCreate::Created(id) = st.shared.op_create("alice") {
            ids.push(id);
        }
        let (s, _, b) = post_async(&st, "alice", "idem:a", Some("cap-1")).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{b}");
        st.shared.op_settle(&ids[0], Ok(Vec::new()));
        let (s, l, b) = post_async(&st, "alice", "idem:a", Some("cap-1")).await;
        assert_eq!(s, StatusCode::ACCEPTED, "the refused start left its key claimed: {b}");
        settled(&st, "alice", l.as_deref().unwrap()).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// A sync run's stored result is not an async replay: the async decoder leaves a sync record alone.
    async fn a_key_settled_by_a_synchronous_call_still_replays_synchronously() {
        let (st, runs) = counting_state();
        let (s, b) = call_as(&st, "alice", "POST", "/act/idem:a", Some("ak-3"), "").await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"));
        let (s, b) = call_as(&st, "alice", "POST", "/act/idem:a", Some("ak-3"), "").await;
        assert_eq!((s, b.as_str()), (StatusCode::OK, "run-0"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_key_shared_async_settled_cases() {
        crate::tests::test_support::run_isolated_async_cases!(
            unpaused;
            a_key_is_shared_by_both_modes,
            a_keyed_async_start_refused_for_capacity_frees_its_claim,
            a_key_settled_by_a_synchronous_call_still_replays_synchronously,
        );
    }
}
