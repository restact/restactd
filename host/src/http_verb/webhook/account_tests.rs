//! The webhook account (ADR-0161 D20): the typed account and its key, what the ledger keeps for it,
//! and its default caps. The cells marked (a) are the account and its billing; those marked (b) are the
//! default. Each runs against `Quotas` and `PrincipalInflight` directly; `wasm_exec::webhook_account_tests`
//! and `wasm_exec::http_isolation_tests::webhook_account` drive the same rules through invocations.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::account::CostAccount;
use crate::principal_inflight::PrincipalInflight;
use crate::quota::{ManualClock, Quotas};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// A `RESTACT_*` lookup over `pairs`, so a cell sets the operator's variables without the process environment.
pub(crate) fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |k| m.get(k).cloned()
}

fn key(account: &CostAccount) -> String {
    account.quota_key()
}

// ---- the typed account (a) -------------------------------------------------------------------------------

/// (a) A principal's key is its label; a webhook account's is U+0001, `webhook`, U+0001 and the owner.
#[test]
fn a_principals_key_is_its_label_and_a_webhook_accounts_is_the_prefixed_owner() {
    assert_eq!(CostAccount::principal("alice").quota_key(), "alice");
    assert_eq!(CostAccount::webhook("alice").quota_key(), "\u{1}webhook\u{1}alice");
    assert!(CostAccount::webhook("alice").is_webhook());
    assert!(!CostAccount::principal("alice").is_webhook());
    assert_ne!(CostAccount::webhook("alice"), CostAccount::principal("alice"), "the same subject is two accounts");
}

/// (a) Negative: no label an identity path can produce equals a webhook key. Every identity path refuses a
/// control character (`reserved_external_subject_tests` pins each path); here the keys of every owner shape
/// differ from every label, including a label that spells the prefix without its control bytes.
#[test]
fn no_principal_label_equals_a_webhook_key() {
    let owners = ["alice", "anonymous", "webhook", "webhookalice", "webhook alice", "a\u{1}b"];
    for owner in owners {
        let w = CostAccount::webhook(owner).quota_key();
        assert!(w.starts_with('\u{1}'), "{owner:?}: {w:?}");
        for label in owners.iter().chain(&["", "\u{2}webhook\u{2}alice", "webhookalice", "webhook\u{200B}alice"]) {
            assert_ne!(CostAccount::principal(label).quota_key(), w, "label {label:?} must not equal the key of owner {owner:?}");
        }
    }
}

// ---- the ledger keeps the account apart (a) -------------------------------------------------------------

/// (a) A webhook account's calls and fuel are its own tally: the owner's principal label, `anonymous` and
/// another owner's account read nothing, whether or not a principal cap is configured.
#[test]
fn a_debit_to_a_webhook_account_leaves_every_other_tally_unchanged() {
    for vars in [&[][..], &[("RESTACT_QUOTA_CALLS", "1000")][..]] {
        let q = Quotas::from_lookup(&lookup(vars));
        let acct = CostAccount::webhook("alice");
        q.debit_account(&acct, 40);
        q.debit_account(&acct, 2);
        assert_eq!(q.account_usage(&acct), (42, 2), "{vars:?}: the account is billed");
        for other in [CostAccount::principal("alice"), CostAccount::principal("anonymous"), CostAccount::webhook("bob")] {
            assert_eq!(q.account_usage(&other), (0, 0), "{vars:?}: {other:?} is untouched");
        }
        assert!(q.exceeded("alice").is_none() && q.exceeded("anonymous").is_none());
    }
}

/// (a) A principal's own tallies are unchanged by the account's existence: a principal account is billed under
/// its label as before, and with no principal cap it keeps none (the open posture).
#[test]
fn a_principal_account_is_billed_under_its_label_and_only_when_a_principal_cap_is_set() {
    let open = Quotas::from_lookup(&lookup(&[]));
    open.debit_account(&CostAccount::principal("bob"), 7);
    assert_eq!(open.account_usage(&CostAccount::principal("bob")), (0, 0), "no principal cap: nothing is kept");
    let capped = Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "1000")]));
    capped.debit_account(&CostAccount::principal("bob"), 7);
    assert_eq!(capped.account_usage(&CostAccount::principal("bob")), (7, 1));
    capped.debit(&key(&CostAccount::principal("bob")), 3);
    assert_eq!(capped.account_usage(&CostAccount::principal("bob")), (10, 2), "the label-keyed debit and the typed one share a tally");
}

/// (a) Egress calls, bytes and wall time are billed to the account, never to the owner's label, and a cap the
/// operator sets applies to the account as it does to a principal. Storage and egress take no default.
#[test]
fn egress_is_billed_to_the_account_and_an_operators_cap_applies_to_it() {
    let acct = CostAccount::webhook("alice");
    let q = Quotas::from_lookup(&lookup(&[]));
    for _ in 0..5 {
        q.debit_egress_account(&acct, 1_000_000, 900);
    }
    assert_eq!(q.account_egress_usage(&acct), (5, 5_000_000, 4500));
    assert_eq!(q.account_egress_usage(&CostAccount::principal("alice")), (0, 0, 0), "the owner's own egress tally is untouched");
    assert_eq!(q.egress_usage("alice"), (0, 0, 0));
    assert!(q.egress_exceeded_account(&acct).is_none(), "egress takes no default cap");

    let q = Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_EGRESS_CALLS", "2")]));
    q.debit_egress_account(&acct, 10, 1);
    assert!(q.egress_exceeded_account(&acct).is_none(), "one call used, the second is admitted");
    q.debit_egress_account(&acct, 10, 1);
    let hit = q.egress_exceeded_account(&acct).expect("the account is at its egress cap");
    assert_eq!(hit.dimension, "egress_calls");
    assert!(q.egress_exceeded_account(&CostAccount::webhook("bob")).is_none(), "another owner's account has its own tally");
    assert!(q.egress_exceeded_account(&CostAccount::principal("alice")).is_none(), "and so does the owner's label");
}

/// (a) A refusal for the account names it, so the owner knows which tally to look at; a principal's does not.
#[test]
fn an_account_refusal_names_the_owners_webhook_account_and_a_principals_does_not() {
    let q = Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "2")]));
    let acct = CostAccount::webhook("alice");
    q.seed_account_usage(&acct, 0, 2);
    let hit = q.exceeded_account(&acct).expect("at its cap");
    assert_eq!(hit.dimension, "calls");
    assert!(hit.detail().contains("the owner's webhook account"), "{}", hit.detail());
    q.seed_account_usage(&CostAccount::principal("alice"), 0, 2);
    let hit = q.exceeded_account(&CostAccount::principal("alice")).expect("a principal at its cap");
    assert!(!hit.detail().contains("webhook account"), "a principal's refusal is unchanged: {}", hit.detail());
}

// ---- the in-flight slot (a) -------------------------------------------------------------------------------

/// (a) A verified delivery takes its slot under the account's key at the per-principal cap: the owner's
/// webhook account gets the per-principal cap (not the anonymous one), and a flood to it neither shares nor
/// starves the owner's own slots or the anonymous bucket.
#[test]
fn a_delivery_takes_its_slot_under_the_accounts_key_at_the_per_principal_cap() {
    let pi = Arc::new(PrincipalInflight::new(Some(2), Some(1)));
    let acct = CostAccount::webhook("alice");
    let a = pi.try_slot_account(&acct).expect("admitted").expect("a capped account gets a slot");
    let b = pi.try_slot_account(&acct).expect("a second slot: the per-principal cap is 2, the anonymous cap 1 does not apply");
    assert!(b.is_some());
    assert!(pi.try_slot_account(&acct).is_err(), "the third is refused at the cap");
    assert_eq!(pi.live_keys(), 1, "one key holds the slots");
    // The flood does not touch the owner's own label or the anonymous bucket.
    let own = pi.try_slot_account(&CostAccount::principal("alice")).expect("admitted");
    assert!(own.is_some(), "the owner's own slots are separate");
    let anon = pi.try_slot_account(&CostAccount::principal("anonymous")).expect("admitted");
    assert!(anon.is_some(), "the anonymous bucket is separate");
    assert_eq!(pi.live_keys(), 3);
    drop((a, b, own, anon));
    assert_eq!(pi.live_keys(), 0, "a released slot leaves no key behind");
    assert!(pi.try_slot_account(&acct).expect("admitted again after release").is_some());
}

// ---- the default (b) ----------------------------------------------------------------------------------------

/// (b) With no `RESTACT_QUOTA_*` set, an account is bounded at 65536 calls over 86400 seconds, with a
/// `Retry-After` that is the rest of that window; a principal's 65537th call is admitted.
#[test]
fn with_no_quota_variable_set_the_account_is_capped_at_65536_calls_and_a_principal_is_not() {
    let q = Quotas::from_lookup(&lookup(&[]));
    let acct = CostAccount::webhook("alice");
    q.seed_account_usage(&acct, 0, 65535);
    assert!(q.exceeded_account(&acct).is_none(), "the 65536th call is admitted");
    q.seed_account_usage(&acct, 0, 65536);
    let hit = q.exceeded_account(&acct).expect("the 65537th is refused");
    assert_eq!(hit.dimension, "calls");
    assert!(hit.detail().contains("the owner's webhook account"), "{}", hit.detail());
    let retry = hit.retry_after_secs.expect("the account's window gives advice");
    assert!((1..=86400).contains(&retry), "{retry}");
    let p = CostAccount::principal("alice");
    q.seed_account_usage(&p, 0, 65536);
    assert!(q.exceeded_account(&p).is_none(), "a principal's 65537th call is admitted");
    assert!(!q.is_exceeded("alice"));
}

/// (b) The fuel default is 65536 times a default verb's 200,000,000.
#[test]
fn with_no_quota_variable_set_the_account_is_capped_at_13107200000000_fuel() {
    let q = Quotas::from_lookup(&lookup(&[]));
    let acct = CostAccount::webhook("alice");
    q.seed_account_usage(&acct, 13_107_199_999_999, 1);
    assert!(q.exceeded_account(&acct).is_none());
    q.seed_account_usage(&acct, 13_107_200_000_000, 1);
    let hit = q.exceeded_account(&acct).expect("at the fuel cap");
    assert_eq!(hit.dimension, "fuel");
    assert!(hit.detail().contains("the owner's webhook account"), "{}", hit.detail());
    assert!(hit.retry_after_secs.is_some_and(|s| (1..=86400).contains(&s)));
    q.seed_account_usage(&CostAccount::principal("alice"), 13_107_200_000_000, 1);
    assert!(q.exceeded_account(&CostAccount::principal("alice")).is_none(), "a principal has no fuel default");
}

/// (b) The tallies are kept with no principal quota on; a principal's are not.
#[test]
fn the_account_keeps_its_tallies_with_no_principal_quota_on() {
    let q = Quotas::from_lookup(&lookup(&[]));
    q.debit_account(&CostAccount::webhook("alice"), 9);
    q.debit_account(&CostAccount::principal("alice"), 9);
    assert_eq!(q.account_usage(&CostAccount::webhook("alice")), (9, 1));
    assert_eq!(q.account_usage(&CostAccount::principal("alice")), (0, 0));
}

/// (b) `RESTACT_QUOTA_CALLS=5` caps a principal and the account at 5, and the account's fuel stays at its default.
#[test]
fn an_operators_calls_cap_applies_to_the_account_and_its_fuel_keeps_the_default() {
    let q = Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "5")]));
    let acct = CostAccount::webhook("alice");
    let p = CostAccount::principal("bob");
    q.seed_account_usage(&acct, 0, 4);
    q.seed_account_usage(&p, 0, 4);
    assert!(q.exceeded_account(&acct).is_none() && q.exceeded_account(&p).is_none());
    q.seed_account_usage(&acct, 0, 5);
    q.seed_account_usage(&p, 0, 5);
    assert_eq!(q.exceeded_account(&acct).map(|h| h.dimension), Some("calls"), "the account is capped at 5");
    assert_eq!(q.exceeded_account(&p).map(|h| h.dimension), Some("calls"), "and so is a principal");
    q.seed_account_usage(&acct, 13_107_199_999_999, 0);
    assert!(q.exceeded_account(&acct).is_none(), "the fuel dimension still admits below its default");
    q.seed_account_usage(&acct, 13_107_200_000_000, 0);
    assert_eq!(q.exceeded_account(&acct).map(|h| h.dimension), Some("fuel"), "and refuses at it");
}

/// (b) An operator's fuel cap applies to the account as to a principal; the calls default stays.
#[test]
fn an_operators_fuel_cap_applies_to_the_account_and_its_calls_keep_the_default() {
    let q = Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_FUEL", "1000")]));
    let acct = CostAccount::webhook("alice");
    q.seed_account_usage(&acct, 999, 65535);
    assert!(q.exceeded_account(&acct).is_none());
    q.seed_account_usage(&acct, 1000, 0);
    assert_eq!(q.exceeded_account(&acct).map(|h| h.dimension), Some("fuel"));
    q.seed_account_usage(&acct, 0, 65536);
    assert_eq!(q.exceeded_account(&acct).map(|h| h.dimension), Some("calls"));
}

/// (b) `RESTACT_QUOTA_WINDOW_SECS=60` sets the account's window to 60 seconds, and an injected clock past it
/// resets the tally (the next debit restarts it, and a read sees zero without one).
#[test]
fn the_operators_window_is_the_accounts_window_and_a_clock_past_it_resets_the_tally() {
    let clock = ManualClock::new();
    let q = Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "1"), ("RESTACT_QUOTA_WINDOW_SECS", "60")])).with_clock(clock.clone());
    let acct = CostAccount::webhook("alice");
    q.debit_account(&acct, 5);
    let hit = q.exceeded_account(&acct).expect("at its cap");
    assert!(hit.retry_after_secs.is_some_and(|s| (1..=60).contains(&s)), "{:?}", hit.retry_after_secs);
    clock.advance(Duration::from_secs(59));
    assert!(q.exceeded_account(&acct).is_some(), "inside the 60 s window");
    clock.advance(Duration::from_secs(2));
    assert!(q.exceeded_account(&acct).is_none(), "past the window the tally reads as zero");
    assert_eq!(q.account_usage(&acct), (0, 0));
    q.debit_account(&acct, 5);
    assert_eq!(q.account_usage(&acct), (5, 1), "the next debit restarts the tally");
    assert!(q.exceeded_account(&acct).is_some());
}

/// (b) With no window set, a principal's cap is lifetime while the account's window is 86400 seconds.
#[test]
fn with_no_window_set_a_principals_cap_is_lifetime_and_the_accounts_window_is_a_day() {
    let clock = ManualClock::new();
    let q = Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "1")])).with_clock(clock.clone());
    let acct = CostAccount::webhook("alice");
    let p = CostAccount::principal("bob");
    q.debit_account(&acct, 0);
    q.debit_account(&p, 0);
    assert_eq!(q.exceeded_account(&p).and_then(|h| h.retry_after_secs), None, "a lifetime cap advises nothing");
    let retry = q.exceeded_account(&acct).and_then(|h| h.retry_after_secs).expect("the account is windowed");
    assert!((1..=86400).contains(&retry), "{retry}");
    clock.advance(Duration::from_secs(86399));
    assert!(q.exceeded_account(&acct).is_some(), "still inside the day");
    clock.advance(Duration::from_secs(2));
    assert!(q.exceeded_account(&acct).is_none(), "a day on, the account's tally is zero");
    clock.advance(Duration::from_secs(10 * 86400));
    assert!(q.exceeded_account(&p).is_some(), "a principal's lifetime cap never rolls over");
}
