//! restact#1703: one principal's registration create/delete churn must not queue other callers.
//!
//! Every registration write is slowed to `D` by the shared store wrapper, and a create or delete
//! holds the live-table lock across it, so without a per-principal cap an authenticated churner
//! (`RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL`, default 4) puts every other principal and the
//! firing path behind as many writes as it has in flight. The refusal cells run on the in-memory and
//! the filesystem store, the cells that count writes ahead of bob on the in-memory one, all on a multi-thread runtime.
//!
//! Needs the JS runner (targets are JavaScript): skips with a note when absent, panics when
//! `RESTACT_REQUIRE_JS=1`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;

use crate::app_state::AppState;
use crate::tests::grants_tests::token;
use crate::tests::registration_blocking_tests::{fx_with_cap, have_runner, raw, uniq, Fx, ReleaseOnDrop, LEGS};

/// The counting cells run on the in-memory store only, to keep their run time down: a filesystem write
/// is an fsync, and a stall on a shared disk takes seconds (measured). The refusal cells run on both.
const COUNTED: [&str; 1] = ["mem"];

/// Per-write delay under churn.
const D: Duration = Duration::from_millis(40);
/// Concurrent churn loops, far above the default cap of 4: uncapped, the lock queue is this deep.
const K: usize = 64;
/// The default cap the limit is derived from.
const CAP: u32 = 4;

/// `None` is the default cap; a value goes through the boot parser, so the variable's spelling is what is tested.
fn fx_capped(leg: &str, runner: &str, cap: Option<&str>) -> Fx {
    let cap = crate::registrations::parse_registration_writes_cap(cap).expect("a valid cap");
    fx_with_cap(leg, runner, 100_000, cap)
}

async fn deploy(st: &Arc<AppState>, tok: &str, root: &str) {
    let src = r#"function invoke(i){ return "1"; }"#;
    let (s, b) = raw(
        st,
        "POST",
        &format!("/act/modules?verb={root}:tick&kind=action&lang=text/javascript&wall_ms=30000"),
        tok,
        Some("text/javascript"),
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "deploy {root}:tick: {b}");
}

async fn create(st: &Arc<AppState>, tok: &str, root: &str) -> (StatusCode, String) {
    create_every(st, tok, root, 10).await
}

async fn create_every(st: &Arc<AppState>, tok: &str, root: &str, secs: u64) -> (StatusCode, String) {
    raw(
        st,
        "POST",
        "/act/schedules",
        tok,
        Some("application/json"),
        &format!(r#"{{"target":"{root}:tick","intervalSeconds":{secs}}}"#),
    )
    .await
}

fn id_of(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body).unwrap()["id"].as_str().unwrap().to_string()
}

/// alice runs `K` create-then-delete loops until `stop`. A refused request backs off briefly so a
/// capped host is not measured against a spinning client.
fn churn(f: &Fx, root: &str, stop: &Arc<AtomicBool>, loops: usize) -> Vec<tokio::task::JoinHandle<()>> {
    (0..loops)
        .map(|_| {
            let (st, tok, root, stop) = (f.st.clone(), f.tok.clone(), root.to_string(), stop.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    let (s, b) = create_every(&st, &tok, &root, 1_000_000).await;
                    if s == StatusCode::CREATED {
                        let (s, _) = raw(&st, "DELETE", &format!("/act/schedules/{}", id_of(&b)), &tok, None, "").await;
                        if s == StatusCode::TOO_MANY_REQUESTS {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            })
        })
        .collect()
}

async fn stop_churn(stop: &Arc<AtomicBool>, tasks: Vec<tokio::task::JoinHandle<()>>) {
    stop.store(true, Ordering::SeqCst);
    for t in tasks {
        tokio::time::timeout(Duration::from_secs(60), t).await.expect("a churn loop finished").expect("churn task");
    }
}

/// Rounds per counting cell: bob's creates, or his schedule's firings.
const ROUNDS: usize = 12;
/// Writes allowed ahead of bob over `ROUNDS` rounds: a mean of 2 x `CAP`.
const LIMIT: usize = 2 * CAP as usize * ROUNDS;

/// bob creates and deletes while alice churns; returns, for each create, how many registration
/// writes reached the store between his request and his own write.
async fn bob_writes_ahead(f: &Fx, bob: &str, root: &str) -> Vec<usize> {
    let mut ahead = Vec::with_capacity(ROUNDS);
    for _ in 0..ROUNDS {
        let before = f.gate.writes();
        let (s, b) = create(&f.st, bob, root).await;
        assert_eq!(s, StatusCode::CREATED, "bob's create: {b}");
        let at = f.gate.first_put_since("bob", before).expect("bob's create reached the store");
        ahead.push(at - before);
        let (s, _) = raw(&f.st, "DELETE", &format!("/act/schedules/{}", id_of(&b)), bob, None, "").await;
        assert_eq!(s, StatusCode::NO_CONTENT, "bob's delete");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    ahead
}

/// bob's create waits behind the writes that reach the store before his. alice holds at most `CAP`
/// slots, but the registry lock does not serve its waiters in order, so one create can lose the race
/// to her later writes: on average it waits behind about `CAP`, uncapped behind several times that.
/// The cell counts those writes, so slow writes on a loaded runner do not stretch it as they would a
/// time bound, and holds the mean to 2 x `CAP`.
async fn bob_delay() {
    let Some(runner) = have_runner() else { return };
    for leg in COUNTED {
        let f = fx_capped(leg, &runner, None);
        let (root_a, root_b) = (format!("cha{}", uniq()), format!("chb{}", uniq()));
        let bob = token("bob");
        deploy(&f.st, &f.tok, &root_a).await;
        deploy(&f.st, &bob, &root_b).await;
        f.gate.set_delay(D);
        let stop = Arc::new(AtomicBool::new(false));
        let tasks = churn(&f, &root_a, &stop, K);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let ahead = bob_writes_ahead(&f, &bob, &root_b).await;
        stop_churn(&stop, tasks).await;
        f.gate.set_delay(Duration::ZERO);
        let total: usize = ahead.iter().sum();
        assert!(
            total <= LIMIT,
            "[{leg}] failed: {total} writes reached the store ahead of bob's {ROUNDS} creates while alice churned {K} loops \
             (per create {ahead:?}); limit {LIMIT}, a mean of 2 x the cap of {CAP}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_principals_create_is_not_queued_behind_a_churner() {
    bob_delay().await;
}

/// bob's schedule fires while alice churns. The claim is a registration write under the same lock, so
/// it is counted like a create: the writes that reach the store between the sweep starting and the
/// claim, held to a mean of 2 x `CAP`. The outcome write takes the same lock; it is not counted, since
/// alice's writes go on while the verb runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_firing_is_not_queued_behind_a_churner() {
    let Some(runner) = have_runner() else { return };
    for leg in COUNTED {
        let f = fx_capped(leg, &runner, None);
        let (root_a, root_b) = (format!("fra{}", uniq()), format!("frb{}", uniq()));
        let bob = token("bob");
        deploy(&f.st, &f.tok, &root_a).await;
        deploy(&f.st, &bob, &root_b).await;
        let (s, b) = create(&f.st, &bob, &root_b).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] bob's schedule: {b}");
        let id = id_of(&b);
        let mut now = f.stored(&id).expect("stored").last_fired_unix;
        f.gate.set_delay(D);
        // Each firing returns how many writes reached the store ahead of its claim.
        let fire = |now: u64| {
            let st = f.st.clone();
            let gate = f.gate.clone();
            async move {
                let before = gate.writes();
                let n = crate::registrations::fire_due_schedules(&st, now).await;
                st.regs.firings_idle().await;
                (n, gate.first_put_since("bob", before).map(|at| at - before))
            }
        };
        now += 10;
        let (n, _) = fire(now).await;
        assert_eq!(n, 1, "[{leg}] the warm-up firing ran");

        let stop = Arc::new(AtomicBool::new(false));
        let tasks = churn(&f, &root_a, &stop, K);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut ahead = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            now += 10;
            let (n, a) = fire(now).await;
            assert_eq!(n, 1, "[{leg}] only bob's schedule {id} is due and it fired under churn");
            ahead.push(a.expect("the firing's claim reached the store"));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        stop_churn(&stop, tasks).await;
        f.gate.set_delay(Duration::ZERO);
        let total: usize = ahead.iter().sum();
        assert!(
            total <= LIMIT,
            "[{leg}] failed: {total} writes reached the store ahead of {ROUNDS} firings' claims while alice churned {K} loops \
             (per firing {ahead:?}); limit {LIMIT}, a mean of 2 x the cap of {CAP}"
        );
    }
}

fn retry_after(h: &axum::http::HeaderMap) -> Option<String> {
    h.get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string)
}

async fn raw_full(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: &str,
    body: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    use axum::body::Body;
    use axum::http::{header, Request};
    use tower::ServiceExt;
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {tok}"));
    if !body.is_empty() {
        b = b.header(header::CONTENT_TYPE, "application/json");
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let (s, h) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (s, h, String::from_utf8_lossy(&bytes).to_string())
}

/// Waits until the held write is reached, so the second request really is concurrent with it.
async fn until_held(f: &Fx, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while f.gate.entered() == 0 {
        assert!(
            Instant::now() < deadline,
            "{what}: the first write never reached its hold (the intercept did not fire)"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn assert_quota_refusal(leg: &str, what: &str, s: StatusCode, h: &axum::http::HeaderMap, b: &str) {
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "[{leg}] {what}: {b}");
    assert_eq!(retry_after(h).as_deref(), Some("1"), "[{leg}] {what}: Retry-After");
    let v: serde_json::Value = serde_json::from_str(b).unwrap_or_else(|_| panic!("[{leg}] {what}: problem body: {b}"));
    assert_eq!(v["restact_code"], "quota", "[{leg}] {what}: {b}");
}

/// Cap 1: alice's second concurrent create is refused at once; bob's is not; her slot frees.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_over_the_cap_is_refused_at_once_and_the_slot_is_released() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx_capped(leg, &runner, Some("1"));
        let (root_a, root_b) = (format!("rfa{}", uniq()), format!("rfb{}", uniq()));
        let bob = token("bob");
        deploy(&f.st, &f.tok, &root_a).await;
        deploy(&f.st, &bob, &root_b).await;
        f.gate.arm(0, 1);
        let _release = ReleaseOnDrop(f.gate.clone());
        let first = tokio::spawn({
            let (st, tok, root) = (f.st.clone(), f.tok.clone(), root_a.clone());
            async move { create(&st, &tok, &root).await }
        });
        until_held(&f, &format!("[{leg}] create")).await;

        let second = tokio::time::timeout(
            Duration::from_secs(2),
            raw_full(
                &f.st,
                "POST",
                "/act/schedules",
                &f.tok,
                &format!(r#"{{"target":"{root_a}:tick","intervalSeconds":10}}"#),
            ),
        )
        .await;
        let (s, h, b) = second.unwrap_or_else(|_| {
            panic!("[{leg}] alice's second concurrent create was not refused while her first was in flight")
        });
        assert_quota_refusal(leg, "second create", s, &h, &b);

        let bob_create = tokio::spawn({
            let (st, root, bob) = (f.st.clone(), root_b.clone(), bob.clone());
            async move { create(&st, &bob, &root).await }
        });
        f.gate.release();
        let (s, b) = first.await.unwrap();
        assert_eq!(s, StatusCode::CREATED, "[{leg}] alice's first create: {b}");
        let (s, b) = bob_create.await.unwrap();
        assert_eq!(s, StatusCode::CREATED, "[{leg}] bob's concurrent create is not counted against alice: {b}");
        let (s, b) = create(&f.st, &f.tok, &root_a).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] alice's next create after the first finished: {b}");
    }
}

/// Cap 1, DELETE: the same refusal and release on the delete path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_over_the_cap_is_refused_at_once_and_the_slot_is_released() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx_capped(leg, &runner, Some("1"));
        let (root_a, root_b) = (format!("rda{}", uniq()), format!("rdb{}", uniq()));
        let bob = token("bob");
        deploy(&f.st, &f.tok, &root_a).await;
        deploy(&f.st, &bob, &root_b).await;
        let (s, b) = create(&f.st, &f.tok, &root_a).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] {b}");
        let d1 = id_of(&b);
        let (s, b) = create(&f.st, &f.tok, &root_a).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] {b}");
        let d2 = id_of(&b);
        let (s, b) = create(&f.st, &bob, &root_b).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] {b}");
        let bob_id = id_of(&b);

        f.gate.arm(0, 1);
        let _release = ReleaseOnDrop(f.gate.clone());
        let first = tokio::spawn({
            let (st, tok, uri) = (f.st.clone(), f.tok.clone(), format!("/act/schedules/{d1}"));
            async move { raw(&st, "DELETE", &uri, &tok, None, "").await }
        });
        until_held(&f, &format!("[{leg}] delete")).await;

        let second = tokio::time::timeout(
            Duration::from_secs(2),
            raw_full(&f.st, "DELETE", &format!("/act/schedules/{d2}"), &f.tok, ""),
        )
        .await;
        let (s, h, b) = second.unwrap_or_else(|_| {
            panic!("[{leg}] alice's second concurrent delete was not refused while her first was in flight")
        });
        assert_quota_refusal(leg, "second delete", s, &h, &b);
        assert!(f.stored(&d2).is_some(), "[{leg}] the refused delete left the schedule in place");

        let bob_del = tokio::spawn({
            let (st, uri, bob) = (f.st.clone(), format!("/act/schedules/{bob_id}"), bob.clone());
            async move { raw(&st, "DELETE", &uri, &bob, None, "").await }
        });
        f.gate.release();
        let (s, b) = first.await.unwrap();
        assert_eq!(s, StatusCode::NO_CONTENT, "[{leg}] alice's first delete: {b}");
        let (s, b) = bob_del.await.unwrap();
        assert_eq!(s, StatusCode::NO_CONTENT, "[{leg}] bob's concurrent delete: {b}");
        let (s, b) = raw(&f.st, "DELETE", &format!("/act/schedules/{d2}"), &f.tok, None, "").await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{leg}] alice's retry after the first finished: {b}");
    }
}

/// Cap 1, create: a client that drops its request once the write has started does not free the
/// slot; it is held until the write ends, so aborting requests is no way around the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_create_keeps_its_slot_until_the_write_ends() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx_capped(leg, &runner, Some("1"));
        let root = format!("dca{}", uniq());
        deploy(&f.st, &f.tok, &root).await;
        f.gate.arm(0, 1);
        let _release = ReleaseOnDrop(f.gate.clone());
        let first = tokio::spawn({
            let (st, tok, root) = (f.st.clone(), f.tok.clone(), root.clone());
            async move { create(&st, &tok, &root).await }
        });
        until_held(&f, &format!("[{leg}] create")).await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled(), "[{leg}] the client request was dropped");

        let (s, h, b) = raw_full(
            &f.st,
            "POST",
            "/act/schedules",
            &f.tok,
            &format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#),
        )
        .await;
        assert_quota_refusal(leg, "create after the client dropped its first", s, &h, &b);

        f.gate.release();
        // The released write is an fsync on the filesystem leg, which can stall for seconds under load.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (s, b) = create(&f.st, &f.tok, &root).await;
            if s == StatusCode::CREATED {
                break;
            }
            assert!(
                s == StatusCode::TOO_MANY_REQUESTS && Instant::now() < deadline,
                "[{leg}] the slot never freed after the write ended: {s} {b}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Cap 1, DELETE: the same hold-until-the-write-ends on the delete path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_delete_keeps_its_slot_until_the_write_ends() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx_capped(leg, &runner, Some("1"));
        let root = format!("dda{}", uniq());
        deploy(&f.st, &f.tok, &root).await;
        let (s, b) = create(&f.st, &f.tok, &root).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] {b}");
        let d1 = id_of(&b);
        let (s, b) = create(&f.st, &f.tok, &root).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] {b}");
        let d2 = id_of(&b);

        f.gate.arm(0, 1);
        let _release = ReleaseOnDrop(f.gate.clone());
        let first = tokio::spawn({
            let (st, tok, uri) = (f.st.clone(), f.tok.clone(), format!("/act/schedules/{d1}"));
            async move { raw(&st, "DELETE", &uri, &tok, None, "").await }
        });
        until_held(&f, &format!("[{leg}] delete")).await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled(), "[{leg}] the client request was dropped");

        let (s, h, b) = raw_full(&f.st, "DELETE", &format!("/act/schedules/{d2}"), &f.tok, "").await;
        assert_quota_refusal(leg, "delete after the client dropped its first", s, &h, &b);
        assert!(f.stored(&d2).is_some(), "[{leg}] the refused delete left the schedule in place");

        f.gate.release();
        // The released write is an fsync on the filesystem leg, which can stall for seconds under load.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (s, b) = raw(&f.st, "DELETE", &format!("/act/schedules/{d2}"), &f.tok, None, "").await;
            if s == StatusCode::NO_CONTENT {
                break;
            }
            assert!(
                s == StatusCode::TOO_MANY_REQUESTS && Instant::now() < deadline,
                "[{leg}] the slot never freed after the write ended: {s} {b}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

mod parse {
    use crate::registrations::parse_registration_writes_cap as parse;

    #[test]
    fn unset_is_the_default_of_four() {
        assert_eq!(parse(None), Ok(Some(4)));
    }

    #[test]
    fn a_number_sets_the_cap() {
        assert_eq!(parse(Some("1")), Ok(Some(1)));
        assert_eq!(parse(Some(" 16 ")), Ok(Some(16)));
    }

    #[test]
    fn zero_and_off_disable_it() {
        assert_eq!(parse(Some("0")), Ok(None));
        assert_eq!(parse(Some("00")), Ok(None));
        assert_eq!(parse(Some("off")), Ok(None));
    }

    #[test]
    fn anything_else_is_refused_naming_the_variable() {
        for raw in ["", "-1", "4x", "four", "1.5", "OFF", "99999999999999999999"] {
            let e = parse(Some(raw)).expect_err(raw);
            assert!(e.contains("RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL"), "{raw:?}: {e}");
        }
    }
}
