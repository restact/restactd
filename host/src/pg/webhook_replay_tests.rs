//! The replay guard on PostgreSQL (ADR-0161 D21). Every time in the guard is the database's, so
//! these tests move time by editing rows, never by waiting. Each test runs in its own scratch
//! database and needs `RESTACT_DATABASE_URL` (it skips without one unless `RESTACT_TEST_REQUIRE_PG` is set).

use std::io;
use std::sync::Arc;

use super::{test_support, PgBackend};
use crate::pg::shared::PgSharedState;
use crate::shared_state::SharedState;
use crate::tests::webhook_replay_tests::{
    audit_lines, cfg, fill_counts_unexpired_only, fill_gauge_and_warning, github_retention_runs_from_acceptance, id,
    owner, run_shared_cases, Rig,
};
use crate::webhook_replay::*;

pub(crate) fn url(what: &str) -> Option<String> {
    let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty());
    if url.is_none() {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP {what}: RESTACT_DATABASE_URL unset");
    }
    url
}

/// Hand `body` the URL of a scratch database, and drop it afterwards.
pub(crate) async fn with_scratch<F, Fut>(what: &str, nodes: u32, body: F)
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let Some(url) = url(what) else { return };
    let mut all = test_support::reserve(nodes * test_support::POOLS_WEIGHT + 4);
    let drop_unit = all.split(1);
    let _lockers = test_support::scope(all);
    let (base, query) =
        url.split_once('?').map(|(a, b)| (a.to_string(), format!("?{b}"))).unwrap_or((url.clone(), String::new()));
    let slash = base.rfind('/').expect("database url has a database name");
    let mut admin = test_support::raw_connect(&url).await.expect("admin connection");
    let name = test_support::create_scratch_database(&mut admin, "pgwr").await.expect("create scratch database");
    let scratch_url = format!("{}/{name}{query}", &base[..slash]);
    let _drop = DropScratch { url: url.clone(), name, unit: Some(drop_unit) };
    drop(admin);
    body(scratch_url).await;
}

/// Drops the scratch database when the body returns or panics, from its own thread and runtime so an
/// unwinding test still cleans up.
pub(crate) struct DropScratch {
    url: String,
    name: String,
    /// Reserved with the test's other units, so the drop never waits on the gate while the test holds its share.
    unit: Option<test_support::Budget>,
}

impl Drop for DropScratch {
    fn drop(&mut self) {
        let (url, name) = (self.url.clone(), self.name.clone());
        let unit = self.unit.take();
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
            let _scope = unit.map(test_support::scope);
            rt.block_on(async {
                if let Ok(mut c) = test_support::raw_connect(&url).await {
                    let _ = sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")))
                        .execute(&mut c)
                        .await;
                }
            });
        })
        .join();
    }
}

fn sql(b: &Arc<PgBackend>, stmt: &'static str, secs: i64) -> io::Result<()> {
    let pool = b.pool();
    b.block(async move {
        sqlx::query(stmt).bind(secs).execute(&pool).await.map_err(io::Error::other)?;
        Ok(())
    })
}

fn scalar_f64(b: &Arc<PgBackend>, stmt: &'static str, id_bytes: Option<Vec<u8>>) -> f64 {
    let pool = b.pool();
    b.block(async move {
        let q = sqlx::query_scalar::<_, f64>(stmt);
        let q = match id_bytes {
            Some(i) => q.bind(i),
            None => q,
        };
        q.fetch_one(&pool).await.map_err(io::Error::other)
    })
    .expect("query")
}

fn scalar_i64(b: &Arc<PgBackend>, stmt: &'static str, id_bytes: Option<Vec<u8>>) -> i64 {
    let pool = b.pool();
    b.block(async move {
        let q = sqlx::query_scalar::<_, i64>(stmt);
        let q = match id_bytes {
            Some(i) => q.bind(i),
            None => q,
        };
        q.fetch_one(&pool).await.map_err(io::Error::other)
    })
    .expect("query")
}

/// The row's state and holder.
fn row(b: &Arc<PgBackend>, n: u8) -> Option<(String, Vec<u8>)> {
    let pool = b.pool();
    b.block(async move {
        sqlx::query_as::<_, (String, Vec<u8>)>("SELECT state, holder FROM webhook_replay WHERE id = $1")
            .bind(id(n).to_vec())
            .fetch_optional(&pool)
            .await
            .map_err(io::Error::other)
    })
    .expect("row")
}

fn db_now(b: &Arc<PgBackend>) -> u64 {
    scalar_i64(b, "SELECT extract(epoch FROM now())::bigint", None) as u64
}

/// Seconds until the row's `lapse_at`, by the database's clock.
fn lapse_in(b: &Arc<PgBackend>, n: u8) -> f64 {
    scalar_f64(
        b,
        "SELECT extract(epoch FROM (lapse_at - now()))::float8 FROM webhook_replay WHERE id = $1",
        Some(id(n).to_vec()),
    )
}

/// Move the row's lapse to `secs` from the database's now (negative: already lapsed).
fn set_lapse(b: &Arc<PgBackend>, n: u8, secs: i64) {
    let pool = b.pool();
    b.block(async move {
        sqlx::query(
            "UPDATE webhook_replay SET lapse_at = now() + make_interval(secs => $2::bigint::float8) WHERE id = $1",
        )
        .bind(id(n).to_vec())
        .bind(secs)
        .execute(&pool)
        .await
        .map_err(io::Error::other)?;
        Ok(())
    })
    .expect("set lapse");
}

fn node(b: &Arc<PgBackend>, lease_secs: u64, refresh: u64) -> PgSharedState {
    let mut c = cfg(1000, None);
    c.lease_secs = lease_secs;
    c.count_refresh_secs = refresh;
    PgSharedState::with_replay(b.clone(), c)
}

fn won(c: WebhookClaim, what: &str) -> HolderToken {
    match c {
        WebhookClaim::Claimed(t) => t,
        other => panic!("{what}: expected Claimed, got {other:?}"),
    }
}

fn ret(b: &Arc<PgBackend>) -> Retention {
    Retention::Until(db_now(b) + 600)
}

/// Time is the database's: `advance` shifts every stored time back, so the identities age.
struct PgRig(Arc<PgBackend>);

impl Rig for PgRig {
    fn name(&self) -> &'static str {
        "postgres"
    }
    fn open(&self, cfg: ReplayConfig) -> Arc<dyn SharedState> {
        let pool = self.0.pool();
        self.0
            .block(async move {
                sqlx::query("DELETE FROM webhook_replay").execute(&pool).await.map_err(io::Error::other)?;
                Ok(())
            })
            .expect("empty the guard");
        Arc::new(PgSharedState::with_replay(self.0.clone(), cfg))
    }
    fn now(&self) -> u64 {
        db_now(&self.0)
    }
    fn advance(&self, secs: u64) {
        sql(
            &self.0,
            "UPDATE webhook_replay SET retain_until = retain_until - $1, claimed_at = claimed_at - $1, \
             lapse_at = lapse_at - make_interval(secs => $1::bigint::float8)",
            secs as i64,
        )
        .expect("age the rows");
    }
}

/// The same retention rule on the database's clock.
#[tokio::test(flavor = "multi_thread")]
async fn pg_github_retention_runs_from_acceptance() {
    with_scratch("pg_github_retention_runs_from_acceptance", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        github_retention_runs_from_acceptance(&PgRig(b));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_cap_semantics_and_claim_table() {
    with_scratch("pg_cap_semantics_and_claim_table", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        run_shared_cases(&PgRig(b));
    })
    .await;
}

/// Two connections race one identity and exactly one wins.
#[tokio::test(flavor = "multi_thread")]
async fn pg_two_nodes_race_one_claim_wins() {
    with_scratch("pg_two_nodes_race_one_claim_wins", 2, |u| async move {
        let (b1, b2) = (test_support::backend(&u).expect("node 1"), test_support::backend(&u).expect("node 2"));
        let (a, c) = (node(&b1, 60, 0), node(&b2, 60, 0));
        let r = ret(&b1);
        let results: Vec<WebhookClaim> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|i| {
                    let g: &PgSharedState = if i % 2 == 0 { &a } else { &c };
                    s.spawn(move || g.webhook_claim(&id(1), &owner(0), r))
                })
                .collect();
            hs.into_iter().map(|h| h.join().expect("racer")).collect()
        });
        let wins = results.iter().filter(|x| matches!(x, WebhookClaim::Claimed(_))).count();
        let busy = results.iter().filter(|x| matches!(x, WebhookClaim::InFlight)).count();
        assert_eq!((wins, busy), (1, 7), "{results:?}");
    })
    .await;
}

/// A claim stamps `lapse_at` and the start re-stamps it, both as the database's now() plus the lease.
#[tokio::test(flavor = "multi_thread")]
async fn pg_claim_and_start_stamp_the_lease_in_database_time() {
    with_scratch("pg_claim_and_start_stamp_the_lease_in_database_time", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 95, 0);
        let t = won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim");
        let at_claim = lapse_in(&b, 1);
        assert!((90.0..=96.0).contains(&at_claim), "the claim stamps now() + lease, got {at_claim}");
        set_lapse(&b, 1, 2);
        assert_eq!(g.webhook_start(&id(1), &t), WebhookStart::Run);
        let at_start = lapse_in(&b, 1);
        assert!((90.0..=96.0).contains(&at_start), "the start stamps it again, got {at_start}");
    })
    .await;
}

/// A row whose `lapse_at` is moved back through SQL lapses; one that is not, does not.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_claim_lapses_when_its_row_says_so() {
    with_scratch("pg_a_claim_lapses_when_its_row_says_so", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 600, 0);
        let first = won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim");
        assert_eq!(g.webhook_claim(&id(1), &owner(0), ret(&b)), WebhookClaim::InFlight);
        set_lapse(&b, 1, -1);
        let second = won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "a lapsed claim is claimable");
        assert_ne!(first, second);
        let (state, holder) = row(&b, 1).expect("one row");
        assert_eq!((state.as_str(), holder), ("pending", second.as_bytes().to_vec()), "the new holder owns the row");
    })
    .await;
}

/// The lapse test is the row's `lapse_at` against the database's now(), never the reader's own lease.
#[tokio::test(flavor = "multi_thread")]
async fn pg_two_nodes_with_different_timeouts_agree_on_a_lapse() {
    with_scratch("pg_two_nodes_with_different_timeouts_agree_on_a_lapse", 2, |u| async move {
        let (b1, b2) = (test_support::backend(&u).expect("node 1"), test_support::backend(&u).expect("node 2"));
        let (short, long) = (node(&b1, 5, 0), node(&b2, 3600, 0));

        // Stamped by the long-lease node, claimed long ago by its own clock but not yet lapsed in the row:
        // the short-lease node must not lapse it from its own configuration.
        won(long.webhook_claim(&id(1), &owner(0), ret(&b1)), "long claims");
        sql(&b1, "UPDATE webhook_replay SET claimed_at = claimed_at - $1", 1000).unwrap();
        set_lapse(&b1, 1, 100);
        assert_eq!(short.webhook_claim(&id(1), &owner(0), ret(&b1)), WebhookClaim::InFlight, "not lapsed in the row");
        assert_eq!(long.webhook_claim(&id(1), &owner(0), ret(&b1)), WebhookClaim::InFlight);

        // Stamped by the short-lease node and lapsed in the row: the long-lease node must not hold on to it
        // because its own lease is longer.
        won(short.webhook_claim(&id(2), &owner(0), ret(&b1)), "short claims");
        set_lapse(&b1, 2, -1);
        won(long.webhook_claim(&id(2), &owner(0), ret(&b1)), "lapsed in the row");
        won(short.webhook_claim(&id(3), &owner(0), ret(&b1)), "another claim");
        set_lapse(&b1, 3, -1);
        won(short.webhook_claim(&id(3), &owner(0), ret(&b1)), "the same node lapses it too");

        // The lease each node stamped is its own.
        won(short.webhook_claim(&id(4), &owner(0), ret(&b1)), "short stamp");
        won(long.webhook_claim(&id(5), &owner(0), ret(&b1)), "long stamp");
        assert!(lapse_in(&b1, 4) < 10.0, "the short node's lease is 5 s");
        assert!(lapse_in(&b1, 5) > 3000.0, "the long node's lease is an hour");
    })
    .await;
}

/// The fence: a holder whose claim lapsed and was re-claimed finds its start updating no row, and answers
/// as `webhook_claim` would.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_lost_start_does_not_run_and_answers_as_the_claim_would() {
    with_scratch("pg_a_lost_start_does_not_run_and_answers_as_the_claim_would", 2, |u| async move {
        let (b1, b2) = (test_support::backend(&u).expect("node 1"), test_support::backend(&u).expect("node 2"));
        let (a, c) = (node(&b1, 60, 0), node(&b2, 60, 0));
        let ta = won(a.webhook_claim(&id(1), &owner(0), ret(&b1)), "A claims");
        set_lapse(&b1, 1, -1);
        let tb = won(c.webhook_claim(&id(1), &owner(0), ret(&b1)), "B re-claims the lapsed claim");

        assert_eq!(
            a.webhook_start(&id(1), &ta),
            WebhookStart::InFlight,
            "B holds a pending claim: A must not run, the answer is 409"
        );
        let (state, holder) = row(&b1, 1).unwrap();
        assert_eq!((state.as_str(), holder), ("pending", tb.as_bytes().to_vec()), "A's start changed nothing");
        assert_eq!(c.webhook_start(&id(1), &tb), WebhookStart::Run, "the current holder starts");

        assert!(c.webhook_accept(&id(1), &tb));
        assert_eq!(a.webhook_start(&id(1), &ta), WebhookStart::Accepted, "B committed: A answers the 200 replay");
    })
    .await;
}

/// A start whose row is still the holder's updates it even when the lease ran out and nobody re-claimed.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_start_by_the_still_current_holder_runs_after_the_lease() {
    with_scratch("pg_a_start_by_the_still_current_holder_runs_after_the_lease", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 60, 0);
        let t = won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim");
        set_lapse(&b, 1, -1);
        assert_eq!(g.webhook_start(&id(1), &t), WebhookStart::Run);
        assert_eq!(
            g.webhook_claim(&id(1), &owner(0), ret(&b)),
            WebhookClaim::InFlight,
            "the re-stamp renewed the lease"
        );
    })
    .await;
}

/// A lost holder's accept and release change nothing and say so.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_lost_holders_accept_and_release_write_a_claim_lost_line() {
    with_scratch("pg_a_lost_holders_accept_and_release_write_a_claim_lost_line", 2, |u| async move {
        let (b1, b2) = (test_support::backend(&u).expect("node 1"), test_support::backend(&u).expect("node 2"));
        let (a, c) = (node(&b1, 60, 0), node(&b2, 60, 0));
        let ta = won(a.webhook_claim(&id(1), &owner(0), ret(&b1)), "A claims");
        set_lapse(&b1, 1, -1);
        let tb = won(c.webhook_claim(&id(1), &owner(0), ret(&b1)), "B re-claims");

        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let _g = tracing::subscriber::set_default(tracing_subscriber::layer::SubscriberExt::with(
            tracing_subscriber::registry(),
            layer.clone(),
        ));
        assert!(!a.webhook_accept(&id(1), &ta), "the lost holder's accept updates no row");
        assert_eq!(audit_lines(&layer, "claim-lost").len(), 1, "an accept that updated no row is audited");
        assert!(!a.webhook_release(&id(1), &ta), "the lost holder's release updates no row");
        assert_eq!(audit_lines(&layer, "claim-lost").len(), 2, "and so is a release");
        let (state, holder) = row(&b1, 1).unwrap();
        assert_eq!((state.as_str(), holder), ("pending", tb.as_bytes().to_vec()), "B's claim is untouched");

        assert!(c.webhook_accept(&id(1), &tb));
        assert_eq!(audit_lines(&layer, "claim-lost").len(), 2, "the holder's own accept writes no such line");
        assert_eq!(c.webhook_claim(&id(1), &owner(0), ret(&b1)), WebhookClaim::Accepted);
    })
    .await;
}

/// `github` retention is 72 hours of the database's clock, whatever the node's.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_github_row_is_retained_72_hours_from_the_database_now() {
    with_scratch("pg_a_github_row_is_retained_72_hours_from_the_database_now", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 60, 0);
        let t = won(g.webhook_claim(&id(1), &owner(0), Retention::For(72 * 3600)), "claim");
        assert!(g.webhook_accept(&id(1), &t));
        let left = scalar_i64(
            &b,
            "SELECT retain_until - extract(epoch FROM now())::bigint FROM webhook_replay WHERE id = $1",
            Some(id(1).to_vec()),
        );
        assert!((72 * 3600 - 5..=72 * 3600 + 5).contains(&left), "retain_until is now() + 72 h in SQL, got {left}");
    })
    .await;
}

/// The guard prunes on its own test, whatever cutoff the leader passes.
#[tokio::test(flavor = "multi_thread")]
async fn pg_the_prune_removes_an_expired_row_whatever_the_leaders_cutoff() {
    with_scratch("pg_the_prune_removes_an_expired_row_whatever_the_leaders_cutoff", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 60, 0);
        for n in [1u8, 2] {
            let t = won(g.webhook_claim(&id(n), &owner(0), ret(&b)), "claim");
            assert!(g.webhook_accept(&id(n), &t));
        }
        let pool = b.pool();
        b.block(async move {
            sqlx::query(
                "UPDATE webhook_replay SET retain_until = extract(epoch FROM now())::bigint - 10 WHERE id = $1",
            )
            .bind(id(1).to_vec())
            .execute(&pool)
            .await
            .map_err(io::Error::other)?;
            Ok(())
        })
        .unwrap();
        // A cutoff of 0 is far in the past: the old prune tests would delete nothing with it.
        let mut c = test_support::raw_connect(&u).await.expect("prune connection");
        crate::pg::prune_tick(&mut c, 0, 0).await;
        assert!(row(&b, 1).is_none(), "the expired row went on the guard's own retain_until test");
        assert!(row(&b, 2).is_some(), "an unexpired row stays");
    })
    .await;
}

/// The count a node caches is topped up by the claims it made itself.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_node_counts_its_own_claims_beside_a_cached_count() {
    with_scratch("pg_a_node_counts_its_own_claims_beside_a_cached_count", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let mut c = cfg(1000, Some(3));
        c.count_refresh_secs = 3600;
        let g = PgSharedState::with_replay(b.clone(), c);
        for n in 1..=3 {
            won(g.webhook_claim(&id(n), &owner(0), ret(&b)), "within the cap");
        }
        assert_eq!(g.webhook_claim(&id(4), &owner(0), ret(&b)), WebhookClaim::Full(FullScope::Owner));
        won(g.webhook_claim(&id(5), &owner(1), ret(&b)), "another owner");
    })
    .await;
}

/// The fill gauge and the 80% warning run on PostgreSQL too, from the shared cases.
#[tokio::test(flavor = "multi_thread")]
async fn pg_the_fill_gauge_and_the_eighty_percent_warning() {
    with_scratch("pg_the_fill_gauge_and_the_eighty_percent_warning", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let rig = PgRig(b);
        fill_gauge_and_warning(&rig);
        fill_counts_unexpired_only(&rig);
    })
    .await;
}

/// The operator reset leaves the table alone.
#[tokio::test(flavor = "multi_thread")]
async fn pg_reset_keeps_the_guard() {
    with_scratch("pg_reset_keeps_the_guard", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 60, 0);
        let t = won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim");
        assert!(g.webhook_accept(&id(1), &t));
        assert!(matches!(g.idem_claim("ck"), crate::shared_state::IdemOutcome::Claimed));
        g.idem_commit("ck", b"x".to_vec());
        g.reset();
        assert_eq!(g.webhook_claim(&id(1), &owner(0), ret(&b)), WebhookClaim::Accepted);
        assert!(
            matches!(g.idem_claim("ck"), crate::shared_state::IdemOutcome::Claimed),
            "the idempotency cache was cleared"
        );
    })
    .await;
}

/// The store's operator wipe truncates data tables only: the guard's row and its answer survive it.
#[tokio::test(flavor = "multi_thread")]
async fn pg_the_store_wipe_leaves_the_guard_table_alone() {
    with_scratch("pg_the_store_wipe_leaves_the_guard_table_alone", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 60, 0);
        let t = won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim");
        assert!(g.webhook_accept(&id(1), &t));
        let store = crate::pg::store::PgStore::from_backend_with_object_cap(b.clone(), None);
        crate::store::Store::wipe_all(&store).expect("wipe");
        g.reset();
        assert_eq!(row(&b, 1).map(|r| r.0), Some("accepted".to_string()), "the row is still there");
        assert_eq!(g.webhook_claim(&id(1), &owner(0), ret(&b)), WebhookClaim::Accepted);
    })
    .await;
}

fn exec(b: &Arc<PgBackend>, stmt: &'static str) {
    let pool = b.pool();
    b.block(async move {
        sqlx::query(stmt).execute(&pool).await.map_err(io::Error::other)?;
        Ok(())
    })
    .expect("exec");
}

/// A pending row past its `retain_until` but inside its lease is kept by the prune and not taken over:
/// it lives until its outcome, as on Mem and Fs.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_pending_row_past_retain_until_inside_its_lease_is_kept() {
    with_scratch("pg_a_pending_row_past_retain_until_inside_its_lease_is_kept", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 600, 0);
        let t = won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim");
        exec(&b, "UPDATE webhook_replay SET retain_until = extract(epoch FROM now())::bigint - 10");
        let mut c = test_support::raw_connect(&u).await.expect("prune connection");
        crate::pg::prune_tick(&mut c, 0, 0).await;
        assert!(row(&b, 1).is_some(), "the prune keeps a pending row inside its lease");
        assert_eq!(g.webhook_claim(&id(1), &owner(0), ret(&b)), WebhookClaim::InFlight, "and it is not taken over");
        assert!(g.webhook_accept(&id(1), &t), "the holder still commits");
    })
    .await;
}

/// A lapsed pending row past `retain_until` is pruned and can be taken over.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_lapsed_pending_row_past_retain_until_goes() {
    with_scratch("pg_a_lapsed_pending_row_past_retain_until_goes", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 600, 0);
        won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim");
        exec(&b, "UPDATE webhook_replay SET retain_until = extract(epoch FROM now())::bigint - 10");
        set_lapse(&b, 1, -1);
        let mut c = test_support::raw_connect(&u).await.expect("prune connection");
        crate::pg::prune_tick(&mut c, 0, 0).await;
        assert!(row(&b, 1).is_none(), "a lapsed pending row past retain_until is pruned");
    })
    .await;
}

/// An expired identity is not taken over while the host is at its cap.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_takeover_is_refused_at_a_full_cap() {
    with_scratch("pg_a_takeover_is_refused_at_a_full_cap", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let mut c = cfg(2, None);
        c.lease_secs = 60;
        let g = PgSharedState::with_replay(b.clone(), c);
        for n in [1u8, 2] {
            let t = won(g.webhook_claim(&id(n), &owner(0), ret(&b)), "claim");
            assert!(g.webhook_accept(&id(n), &t));
        }
        exec(
            &b,
            "INSERT INTO webhook_replay (id, owner, holder, state, retain_until, claimed_at, lapse_at) \
                  SELECT decode(repeat('03', 32), 'hex'), owner, holder, state, retain_until, claimed_at, lapse_at \
                  FROM webhook_replay WHERE id = decode(repeat('01', 32), 'hex') LIMIT 1",
        );
        exec(
            &b,
            "UPDATE webhook_replay SET retain_until = extract(epoch FROM now())::bigint - 10 \
                  WHERE id = decode(repeat('01', 32), 'hex')",
        );
        let before = row(&b, 1);
        assert_eq!(
            g.webhook_claim(&id(1), &owner(0), ret(&b)),
            WebhookClaim::Full(FullScope::Host),
            "two other identities are live, so the expired row is not taken over"
        );
        assert_eq!(row(&b, 1), before, "the refused takeover changed nothing");
    })
    .await;
}

/// A database error on a claim or a start is refused (the guard fails closed), but never as `InFlight`, which
/// would attest that a first delivery is running.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_database_error_fails_closed() {
    with_scratch("pg_a_database_error_fails_closed", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 60, 0);
        let t = won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim");
        exec(&b, "ALTER TABLE webhook_replay RENAME TO webhook_replay_away");
        let claim = g.webhook_claim(&id(2), &owner(0), ret(&b));
        assert_eq!(claim, WebhookClaim::Unavailable, "a claim that cannot be recorded");
        assert_eq!(g.webhook_start(&id(1), &t), WebhookStart::Unavailable);
        exec(&b, "ALTER TABLE webhook_replay_away RENAME TO webhook_replay");
        assert_eq!(g.webhook_start(&id(1), &t), WebhookStart::Run, "the guard recovers with the table");
    })
    .await;
}

/// A start whose claim was lost and whose row is gone is refused with no holder attested; the sender's retry claims
/// afresh.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_start_whose_row_is_gone_is_unavailable() {
    with_scratch("pg_a_start_whose_row_is_gone_is_unavailable", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 60, 0);
        let t = won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim");
        exec(&b, "DELETE FROM webhook_replay");
        assert_eq!(g.webhook_start(&id(1), &t), WebhookStart::Unavailable);
        won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "the retry claims afresh");
    })
    .await;
}

/// The claim statement itself failing (counts still cached) is refused, not as in flight, and records nothing.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_failed_claim_statement_fails_closed() {
    with_scratch("pg_a_failed_claim_statement_fails_closed", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 60, 1000);
        won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim caches the counts");
        exec(&b, "ALTER TABLE webhook_replay RENAME TO webhook_replay_away");
        assert_eq!(g.webhook_claim(&id(2), &owner(0), ret(&b)), WebhookClaim::Unavailable);
        exec(&b, "ALTER TABLE webhook_replay_away RENAME TO webhook_replay");
        assert!(row(&b, 2).is_none(), "the refused claim left no row");
    })
    .await;
}

/// A claim that committed but whose reply was lost takes its own row back, and never another holder's.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_claim_whose_reply_is_lost_leaves_no_row_of_its_own() {
    with_scratch("pg_a_claim_whose_reply_is_lost_leaves_no_row_of_its_own", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 60, 0);
        crate::pg::shared::LOSE_CLAIM_REPLY.set(true);
        assert_eq!(g.webhook_claim(&id(1), &owner(0), ret(&b)), WebhookClaim::Unavailable);
        assert!(row(&b, 1).is_none(), "the row this claim inserted");
        let t = won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "a resend runs at once");

        crate::pg::shared::LOSE_CLAIM_REPLY.set(true);
        assert_eq!(g.webhook_claim(&id(1), &owner(0), ret(&b)), WebhookClaim::Unavailable);
        assert_eq!(g.webhook_start(&id(1), &t), WebhookStart::Run, "the other holder keeps its row");
    })
    .await;
}

/// With no random bytes there is no holder token: refused as unavailable, and nothing recorded.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_failed_random_source_refuses_the_claim_as_unavailable() {
    with_scratch("pg_a_failed_random_source_refuses_the_claim_as_unavailable", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let g = node(&b, 60, 0);
        crate::webhook_replay::RANDOM_DOWN.set(true);
        let claim = g.webhook_claim(&id(1), &owner(0), ret(&b));
        crate::webhook_replay::RANDOM_DOWN.set(false);
        assert_eq!(claim, WebhookClaim::Unavailable);
        assert!(row(&b, 1).is_none(), "nothing was recorded");
    })
    .await;
}

/// A pending row past `retain_until` but inside its lease still counts against the cap.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_pending_row_past_retain_until_still_counts_against_the_cap() {
    with_scratch("pg_a_pending_row_past_retain_until_still_counts_against_the_cap", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let mut c = cfg(1, None);
        c.lease_secs = 600;
        let g = PgSharedState::with_replay(b.clone(), c);
        won(g.webhook_claim(&id(1), &owner(0), ret(&b)), "claim");
        exec(&b, "UPDATE webhook_replay SET retain_until = extract(epoch FROM now())::bigint - 10");
        assert_eq!(g.webhook_claim(&id(2), &owner(0), ret(&b)), WebhookClaim::Full(FullScope::Host));
        assert_eq!(g.webhook_replay_fill(&owner(0)).host_count, 1, "the gauge counts it too");
    })
    .await;
}

/// A pending row with no lapse would never be taken over, so the table refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_pending_row_without_a_lapse_is_refused() {
    with_scratch("pg_a_pending_row_without_a_lapse_is_refused", 1, |u| async move {
        let b = test_support::backend(&u).expect("connect");
        let pool = b.pool();
        let r = b.block(async move {
            sqlx::query(
                "INSERT INTO webhook_replay (id, owner, holder, state, retain_until, claimed_at, lapse_at) \
                 VALUES (decode(repeat('01', 32), 'hex'), decode(repeat('00', 16), 'hex'), decode(repeat('02', 16), 'hex'), 'pending', 1, 1, NULL)",
            )
            .execute(&pool)
            .await
            .map_err(io::Error::other)?;
            Ok(())
        });
        assert!(r.is_err(), "a pending row with a NULL lapse_at is refused");
        exec(&b, "INSERT INTO webhook_replay (id, owner, holder, state, retain_until, claimed_at, lapse_at) \
                  VALUES (decode(repeat('01', 32), 'hex'), decode(repeat('00', 16), 'hex'), decode(repeat('02', 16), 'hex'), 'accepted', 1, 1, NULL)");
    })
    .await;
}
