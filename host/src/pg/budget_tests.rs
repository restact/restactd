//! restact#1166: the PostgreSQL test connection budget.
//!
//! CI's postgres is a service container whose `max_connections` (100) cannot be raised, so the
//! tests cap themselves. The shared test builder (`pg::test_support`) caps every pool at
//! `TEST_POOL_MAX_CONNECTIONS` and holds connection units from a process-wide budget for the life
//! of each backend. `TEST_CONN_PERMITS` sizes that budget (`TOTAL_UNITS`) in default backends.
//! `MAX_EXTRA_LOCKERS` is the most single connections (advisory-lock holders, raw `PgConnection`s)
//! a default backend's reservation covers beside its pools. This file states the contract.

use super::test_support::{BACKEND_POOLS, MAX_EXTRA_LOCKERS, TEST_CONN_PERMITS, TEST_POOL_MAX_CONNECTIONS};

/// Leaves room for the server's reserved superuser slots, the control connections of the CI
/// leg itself and spawned child hosts.
const CEILING: u32 = 80;

#[test]
fn the_worst_case_test_connection_count_stays_under_the_ceiling() {
    let per_holder = BACKEND_POOLS * TEST_POOL_MAX_CONNECTIONS + MAX_EXTRA_LOCKERS;
    let worst = TEST_CONN_PERMITS * per_holder;
    assert!(
        worst <= CEILING,
        "{TEST_CONN_PERMITS} permits x ({BACKEND_POOLS} pools x {TEST_POOL_MAX_CONNECTIONS} + {MAX_EXTRA_LOCKERS} lockers) = {worst} > {CEILING}"
    );
}

#[test]
fn the_budget_is_usable() {
    assert!(TEST_CONN_PERMITS >= 2, "one permit would serialize every PG test");
    assert!(TEST_POOL_MAX_CONNECTIONS >= 2, "a query needs a connection beside a held lock");
    assert!(BACKEND_POOLS >= 3, "a backend has a query, a lock and a listener pool");
}
