//! The webhook account on PostgreSQL (ADR-0161 D20). The key starts with U+0001, which a `text` column holds
//! and a NUL-free value must; the window is the account's own, per call, judged by the database's clock, so
//! these cells move time by editing `window_start`, never by waiting. They need `RESTACT_DATABASE_URL` (a skip without one unless `RESTACT_TEST_REQUIRE_PG` is set).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io;
use std::sync::Arc;

use super::{test_support, PgBackend, PgQuotaStore};
use crate::auth::Principal;
use crate::http_verb::webhook::account::CostAccount;
use crate::http_verb::webhook::account_tests::lookup;
use crate::quota::Quotas;
use crate::tests::grants_tests::uniq;
use crate::wasm_exec::webhook_account_tests::{served, Be, Rig};

fn url(what: &str) -> Option<String> {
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

/// Run `body` over a backend and the ledger on it, built from `vars`, holding the shared lock a database-wide wipe excludes.
fn with_ledger(what: &str, vars: &[(&str, &str)], body: impl FnOnce(&Arc<PgBackend>, Quotas, &str)) {
    let Some(url) = url(what) else { return };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let backend = test_support::backend(&url).expect("connect the PostgreSQL test backend");
    let q = Quotas::with_backend_lookup(Arc::new(PgQuotaStore::new(backend.clone())), &lookup(vars));
    body(&backend, q, &url);
}

/// Set one tally row as if it had been spent `age_secs` ago.
fn put_row(b: &Arc<PgBackend>, tenant: &str, fuel: i64, calls: i64, age_secs: i64) {
    let (pool, tenant) = (b.pool(), tenant.to_string());
    b.block(async move {
        sqlx::query(
            "INSERT INTO quota_usage (tenant, fuel, calls, window_start) \
             VALUES ($1, $2, $3, now() - make_interval(secs => $4::double precision)) \
             ON CONFLICT (tenant) DO UPDATE SET fuel = EXCLUDED.fuel, calls = EXCLUDED.calls, window_start = EXCLUDED.window_start",
        )
        .bind(tenant)
        .bind(fuel)
        .bind(calls)
        .bind(age_secs)
        .execute(&pool)
        .await
        .map_err(io::Error::other)?;
        Ok(())
    })
    .expect("seed the quota row");
}

fn row_count(b: &Arc<PgBackend>, tenant: &str) -> i64 {
    let (pool, tenant) = (b.pool(), tenant.to_string());
    b.block(async move {
        let (n,): (i64,) = sqlx::query_as("SELECT count(*) FROM quota_usage WHERE tenant = $1")
            .bind(tenant)
            .fetch_one(&pool)
            .await
            .map_err(io::Error::other)?;
        Ok(n)
    })
    .expect("count rows")
}

fn tenant_column_type(b: &Arc<PgBackend>) -> String {
    let pool = b.pool();
    b.block(async move {
        let (t,): (String,) = sqlx::query_as("SELECT data_type FROM information_schema.columns WHERE table_name = 'quota_usage' AND column_name = 'tenant'")
            .fetch_one(&pool)
            .await
            .map_err(io::Error::other)?;
        Ok(t)
    })
    .expect("read the column type")
}

fn owner(tag: &str) -> String {
    uniq(tag).chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

/// The tenant column is `text`, so the U+0001 key is stored as written and read back as its own row,
/// beside the owner's label which stays a separate row.
#[test]
fn the_webhook_key_with_its_control_bytes_is_one_row_of_a_text_column() {
    with_ledger(
        "the_webhook_key_with_its_control_bytes_is_one_row_of_a_text_column",
        &[("RESTACT_QUOTA_CALLS", "1000")],
        |b, q, _| {
            assert_eq!(tenant_column_type(b), "text", "a text column holds U+0001; a NUL it could not");
            let o = owner("wk");
            let acct = CostAccount::webhook(&o);
            let key = format!("\u{1}webhook\u{1}{o}");
            q.debit_account(&acct, 40);
            q.debit_account(&acct, 2);
            assert_eq!(row_count(b, &key), 1, "one row under the key, control bytes included");
            assert_eq!(row_count(b, &o), 0, "the owner's own label is a different row, still absent");
            assert_eq!(q.account_usage(&acct), (42, 2));
            assert_eq!(q.account_usage(&CostAccount::principal(&o)), (0, 0));
            q.debit_account(&CostAccount::principal(&o), 5);
            assert_eq!(row_count(b, &o), 1);
            assert_eq!(q.account_usage(&acct), (42, 2), "the owner's own debit does not touch the account");
        },
    );
}

/// With no `RESTACT_QUOTA_*` set, an account whose calls tally stands at 65536 is refused naming the
/// owner's webhook account with a `Retry-After` of at most a day; its fuel at 13107200000000 likewise; a
/// principal at the same tallies is admitted.
#[test]
fn with_no_quota_variable_set_the_account_is_capped_on_postgres_and_a_principal_is_not() {
    with_ledger(
        "with_no_quota_variable_set_the_account_is_capped_on_postgres_and_a_principal_is_not",
        &[],
        |b, q, _| {
            let o = owner("df");
            let acct = CostAccount::webhook(&o);
            let key = acct.quota_key();
            put_row(b, &key, 0, 65535, 0);
            assert!(q.exceeded_account(&acct).is_none(), "the 65536th call is admitted");
            put_row(b, &key, 0, 65536, 0);
            let hit = q.exceeded_account(&acct).expect("the 65537th is refused");
            assert_eq!(hit.dimension, "calls");
            assert!(hit.detail().contains("the owner's webhook account"), "{}", hit.detail());
            assert!(hit.retry_after_secs.is_some_and(|s| (1..=86400).contains(&s)), "{:?}", hit.retry_after_secs);
            put_row(b, &key, 13_107_200_000_000, 1, 0);
            assert_eq!(q.exceeded_account(&acct).map(|h| h.dimension), Some("fuel"));
            let p = owner("pr");
            put_row(b, &p, 13_107_200_000_000, 65536, 0);
            assert!(
                q.exceeded_account(&CostAccount::principal(&p)).is_none(),
                "a principal's 65537th call and its fuel are admitted"
            );
        },
    );
}

/// `RESTACT_QUOTA_CALLS=5` caps both a principal and the account at 5; the account's fuel stays at its default.
#[test]
fn an_operators_calls_cap_binds_both_on_postgres_and_the_accounts_fuel_keeps_its_default() {
    with_ledger(
        "an_operators_calls_cap_binds_both_on_postgres_and_the_accounts_fuel_keeps_its_default",
        &[("RESTACT_QUOTA_CALLS", "5")],
        |b, q, _| {
            let (o, p) = (owner("op"), owner("pp"));
            let acct = CostAccount::webhook(&o);
            let princ = CostAccount::principal(&p);
            put_row(b, &acct.quota_key(), 0, 4, 0);
            put_row(b, &p, 0, 4, 0);
            assert!(q.exceeded_account(&acct).is_none() && q.exceeded_account(&princ).is_none());
            put_row(b, &acct.quota_key(), 0, 5, 0);
            put_row(b, &p, 0, 5, 0);
            assert_eq!(q.exceeded_account(&acct).map(|h| h.dimension), Some("calls"));
            assert_eq!(q.exceeded_account(&princ).map(|h| h.dimension), Some("calls"));
            put_row(b, &acct.quota_key(), 13_107_199_999_999, 0, 0);
            assert!(q.exceeded_account(&acct).is_none());
            put_row(b, &acct.quota_key(), 13_107_200_000_000, 0, 0);
            assert_eq!(q.exceeded_account(&acct).map(|h| h.dimension), Some("fuel"));
        },
    );
}

/// `RESTACT_QUOTA_WINDOW_SECS=60` is the account's window, and the database's clock past it resets the tally.
#[test]
fn the_operators_window_is_the_accounts_window_on_postgres() {
    with_ledger(
        "the_operators_window_is_the_accounts_window_on_postgres",
        &[("RESTACT_QUOTA_CALLS", "1"), ("RESTACT_QUOTA_WINDOW_SECS", "60")],
        |b, q, _| {
            let acct = CostAccount::webhook(&owner("w6"));
            put_row(b, &acct.quota_key(), 0, 1, 30);
            let hit = q.exceeded_account(&acct).expect("30 s into a 60 s window");
            assert!(hit.retry_after_secs.is_some_and(|s| (1..=30).contains(&s)), "{:?}", hit.retry_after_secs);
            put_row(b, &acct.quota_key(), 0, 1, 61);
            assert!(q.exceeded_account(&acct).is_none(), "61 s on, the tally reads as zero");
            q.debit_account(&acct, 3);
            assert_eq!(q.account_usage(&acct), (3, 1), "the next debit restarts the tally");
        },
    );
}

/// With the window unset and `RESTACT_QUOTA_CALLS` set, a principal's cap stays lifetime and the account's
/// window is 86400 s. The window is passed per call, so one ledger serves both kinds.
#[test]
fn with_no_window_set_a_principals_cap_is_lifetime_and_the_accounts_a_day_on_postgres() {
    with_ledger(
        "with_no_window_set_a_principals_cap_is_lifetime_and_the_accounts_a_day_on_postgres",
        &[("RESTACT_QUOTA_CALLS", "1")],
        |b, q, _| {
            let (acct, p) = (CostAccount::webhook(&owner("dy")), owner("lf"));
            let princ = CostAccount::principal(&p);
            put_row(b, &acct.quota_key(), 0, 1, 3600);
            let hit = q.exceeded_account(&acct).expect("an hour into a day");
            assert!(hit.retry_after_secs.is_some_and(|s| (1..=86400).contains(&s)), "{:?}", hit.retry_after_secs);
            put_row(b, &acct.quota_key(), 0, 1, 86401);
            assert!(q.exceeded_account(&acct).is_none(), "a day on, the account is reset");
            put_row(b, &p, 0, 1, 10 * 86400);
            let hit = q.exceeded_account(&princ).expect("a lifetime cap never rolls over");
            assert_eq!(hit.retry_after_secs, None);
        },
    );
}

/// (a, b) Through invocations on both backends over a PostgreSQL store: an exhausted account is `429` naming the
/// owner's webhook account, a delivery debits the row under the key and no other, and a principal's call past
/// 65536 is admitted.
#[test]
fn deliveries_on_postgres_bill_and_refuse_the_account_on_both_backends() {
    let Some(url) = url("deliveries_on_postgres_bill_and_refuse_the_account_on_both_backends") else { return };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    for be in [Be::InProc, Be::Proc] {
        let backend = test_support::backend(&url).expect("connect the PostgreSQL test backend");
        let store: Arc<dyn crate::store::Store> =
            Arc::new(crate::pg::PgStore::from_backend_with_caps(backend.clone(), None, None));
        let q = Quotas::with_backend_lookup(Arc::new(PgQuotaStore::new(backend.clone())), &lookup(&[]));
        let rig = Rig::over(be, store, tempfile::tempdir().expect("tempdir"), Some(&url), q);
        let o = owner("iv");
        let acct = CostAccount::webhook(&o);
        let n = format!("[{be:?}]");
        // Each message carries the executor and the observed value on its own line, worded so a log filter for
        // `fail` keeps it: the libtest "panicked at" line above it, and assert_eq's left/right lines, may not survive.
        let t = std::time::Instant::now();
        rig.deliver(&Principal::default(), acct.clone())
            .unwrap_or_else(|e| panic!("{n} the delivery failed after {:?}: {e:?}", t.elapsed()));
        let rows = row_count(&backend, &acct.quota_key());
        assert_eq!(rows, 1, "{n} the debit landed on the account's row: {rows} rows");
        let rows = row_count(&backend, &o);
        assert_eq!(rows, 0, "{n} the owner's own label has no row: {rows} rows");

        put_row(&backend, &acct.quota_key(), 0, 65536, 0);
        let refused = rig.deliver(&Principal::default(), acct.clone()).err();
        let (status, detail, retry) =
            served(refused.unwrap_or_else(|| panic!("{n} failed: the delivery at the default cap was admitted")));
        assert_eq!(status, 429, "{n} status {status}: {detail}");
        assert!(detail.contains("the owner's webhook account"), "{n} failed: detail {detail}");
        let retry = retry.unwrap_or_else(|| panic!("{n} failed: the 429 has no Retry-After"));
        assert!(retry.parse::<u64>().expect("seconds") <= 86400, "{n} failed: Retry-After {retry}");

        let erin = owner("er");
        put_row(&backend, &erin, 0, 65536, 0);
        let who = Principal { subject: Some(erin), ..Default::default() };
        let t = std::time::Instant::now();
        rig.call(&who)
            .unwrap_or_else(|e| panic!("{n} a principal's 65537th call failed after {:?}: {e:?}", t.elapsed()));
    }
}
