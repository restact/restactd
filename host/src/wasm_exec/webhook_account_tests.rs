//! The webhook account through invocations (ADR-0161 D20): a delivery is an `invoke_http` whose entry carries
//! the owner's webhook account.
//!
//! Each runs on the in-process executor and under process isolation over a filesystem store (the worker
//! reads the same directory), and the in-process executor also over a memory store. The cells that need a
//! hook or a blob write run the stored probe: `http_isolation_tests::webhook_account`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::invoke_http_tests::{guest, PLAIN};
use super::*;
use crate::executors::Executor;
use crate::http_verb::frame_tests::entry;
use crate::http_verb::webhook::account::CostAccount;
use crate::http_verb::webhook::account_tests::lookup;
use crate::quota::{ManualClock, Quotas};
use crate::store::{FsStore, MemStore};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Be {
    InProc,
    Proc,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stored {
    Mem,
    Fs,
}

/// Every executor and store pairing a cell runs on. Process isolation needs the directory a worker reads.
pub(crate) fn combos() -> [(Be, Stored); 3] {
    [(Be::InProc, Stored::Mem), (Be::InProc, Stored::Fs), (Be::Proc, Stored::Fs)]
}

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

/// An executor over `store` with the plain verb `wa<N>/main:run` deployed, billing `quotas`.
pub(crate) struct Rig {
    pub exec: Arc<dyn Executor>,
    pub quotas: Arc<Quotas>,
    pub route: String,
    _dir: tempfile::TempDir,
}

impl Rig {
    pub(crate) fn new(be: Be, stored: Stored, quotas: Quotas) -> Rig {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn crate::store::Store> = match stored {
            Stored::Mem => Arc::new(MemStore::new()),
            Stored::Fs => Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("store")),
        };
        Self::over(be, store, dir, None, quotas)
    }

    /// The rig over `store`. `pg_url` is what a worker connects to when the store is PostgreSQL.
    pub(crate) fn over(
        be: Be,
        store: Arc<dyn crate::store::Store>,
        dir: tempfile::TempDir,
        pg_url: Option<&str>,
        quotas: Quotas,
    ) -> Rig {
        store.page_token_key(&[7u8; 32]).expect("page-token key");
        let mut inner = WasmtimeExecutor::new(store).expect("executor");
        inner.ctx.quotas = Arc::new(quotas);
        let quotas = inner.ctx.quotas.clone();
        let exec: Arc<dyn Executor> = match be {
            Be::InProc => Arc::new(inner),
            Be::Proc => {
                let mut pe = crate::process_exec::ProcessExecutor::new(
                    inner,
                    pg_url.is_none().then(|| dir.path().to_str().unwrap().to_string()),
                )
                .expect("process executor");
                pe.set_confinement(None);
                pe.with_test_compile_child();
                pe.set_exe(super::http_isolation_tests::worker_script(dir.path(), "conditional", None, pg_url));
                Arc::new(pe)
            }
        };
        let route = format!("wa{}/main:run", NEXT.fetch_add(1, Ordering::SeqCst));
        let opts = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
        exec.deploy(&route, &guest(false, PLAIN), opts).expect("deploys");
        Rig { exec, quotas, route, _dir: dir }
    }

    /// One delivery of the plain verb, billed to `account`, called by `caller`.
    pub(crate) fn deliver(
        &self,
        caller: &Principal,
        account: CostAccount,
    ) -> Result<crate::http_verb::frame::HttpOutcome, InvokeError> {
        self.exec.invoke_http(&self.route, None, caller, Vec::new(), entry("POST").with_account(account))
    }

    /// A plain call as `caller`, billed to the caller's own label.
    pub(crate) fn call(&self, caller: &Principal) -> Result<Vec<u8>, InvokeError> {
        self.exec.invoke(&self.route, None, caller, Vec::new())
    }
}

/// The HTTP status, `restact_code`, detail and `Retry-After` the edge serves for a refusal.
pub(crate) fn served(e: InvokeError) -> (u16, String, Option<String>) {
    let resp = crate::http_util::invoke_error_to_problem("t/main:run", e);
    let retry = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string);
    let status = resp.status().as_u16();
    let bytes = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(axum::body::to_bytes(resp.into_body(), 1 << 20))
        .expect("a body");
    let v: serde_json::Value = serde_json::from_slice(&bytes).expect("a problem body");
    (status, v.get("detail").and_then(serde_json::Value::as_str).unwrap_or_default().to_string(), retry)
}

fn account() -> CostAccount {
    CostAccount::webhook("alice")
}

// ---- billing ------------------------------------------------------------------------------------------

/// An invocation with a cost account debits it, and leaves both `anonymous` and the owner's own usage
/// unchanged. Control: a plain call bills the caller's own label, so the zeros below are not a quota that is off.
#[test]
fn a_delivery_debits_the_owners_webhook_account_and_leaves_anonymous_and_the_owner_unchanged() {
    for (be, stored) in combos() {
        let rig = Rig::new(be, stored, Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "1000")])));
        let anon = Principal::default();
        let n = format!("[{be:?}/{stored:?}]");
        rig.call(&anon).expect("control: a plain call runs");
        assert_eq!(
            rig.quotas.account_usage(&CostAccount::principal("anonymous")).1,
            1,
            "{n} control: a plain call bills its caller"
        );

        for caller in [&anon, &who("alice")] {
            rig.deliver(caller, account()).unwrap_or_else(|e| panic!("{n} the delivery runs: {e:?}"));
        }
        let (fuel, calls) = rig.quotas.account_usage(&account());
        assert_eq!(calls, 2, "{n} each delivery is a call on the account");
        if be == Be::InProc {
            assert!(fuel > 0, "{n} the account pays for the fuel");
        }
        assert_eq!(
            rig.quotas.account_usage(&CostAccount::principal("anonymous")).1,
            1,
            "{n} anonymous is billed for its plain call only"
        );
        assert_eq!(
            rig.quotas.account_usage(&CostAccount::principal("alice")),
            (0, 0),
            "{n} the owner's own usage is untouched"
        );
        assert_eq!(
            rig.quotas.account_usage(&CostAccount::webhook("bob")),
            (0, 0),
            "{n} another owner's account is untouched"
        );
    }
}

/// An exhausted account is `429 quota` before the verb runs, naming the owner's webhook account, with a
/// `Retry-After` of at most a day; a principal at the same cap is refused without that name; another owner's
/// account and the owner's own label are not refused by it.
#[test]
fn an_exhausted_account_is_refused_429_and_nothing_else_is() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = Rig::new(be, stored, Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "3")])));
        rig.quotas.seed_account_usage(&account(), 0, 3);
        let err = rig.deliver(&Principal::default(), account()).expect_err("the account is at its cap");
        match &err {
            InvokeError::Quota(hit) => assert!(hit.pre_run, "{n} refused before the verb starts"),
            other => panic!("{n} expected a quota refusal: {other:?}"),
        }
        let (status, detail, retry) = served(err);
        assert_eq!(status, 429, "{n}");
        assert!(detail.contains("the owner's webhook account"), "{n} {detail}");
        let retry: u64 = retry.expect("the account's window gives a Retry-After").parse().expect("seconds");
        assert!((1..=86400).contains(&retry), "{n} {retry}");

        rig.deliver(&Principal::default(), CostAccount::webhook("bob"))
            .unwrap_or_else(|e| panic!("{n} another owner's account is unaffected: {e:?}"));
        rig.call(&who("alice")).unwrap_or_else(|e| panic!("{n} the owner's own label is unaffected: {e:?}"));

        rig.quotas.seed_account_usage(&CostAccount::principal("carol"), 0, 3);
        let (status, detail, _) = served(rig.call(&who("carol")).expect_err("a principal at the cap"));
        assert_eq!(status, 429, "{n}");
        assert!(!detail.contains("webhook account"), "{n} a principal's refusal does not name an account: {detail}");
    }
}

/// The guest-log bucket is the account's: a delivery whose verb logs fills a bucket keyed by the account,
/// not by the caller's label. In process only: a worker's limiter is its own.
#[test]
fn the_guest_log_bucket_of_a_delivery_is_the_accounts() {
    let e = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    let route = format!("wa{}/logger:run", NEXT.fetch_add(1, Ordering::SeqCst));
    let opts = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
    e.deploy(&route, &logging_guest(), opts).expect("deploys");
    e.invoke(&route, None, &who("erin"), Vec::new()).expect("control: a plain call logs");
    let keys = e.ctx.guest_log_limiter.bucket_keys();
    assert!(keys.contains(&"erin".to_string()), "control: a plain call's bucket is its caller's: {keys:?}");

    e.invoke_http(&route, None, &who("frank"), Vec::new(), entry("POST").with_account(account()))
        .expect("the delivery logs");
    let keys = e.ctx.guest_log_limiter.bucket_keys();
    assert!(keys.contains(&account().quota_key()), "the bucket is keyed by the account: {keys:?}");
    assert!(!keys.contains(&"frank".to_string()), "the delivery's caller has no bucket: {keys:?}");
}

/// A component that imports the ambient `host` interface and logs once.
fn logging_guest() -> Vec<u8> {
    let src = r#"(component
  (import "rest-act:plugin/host@0.1.0" (instance $h
    (type $ll (enum "trace" "debug" "info" "warn" "error"))
    (export "log-level" (type $level (eq $ll)))
    (export "log" (func (param "level" $level) (param "message" string)))))
  (core module $mem
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096))
  (core instance $mi (instantiate $mem))
  (alias export $h "log" (func $log))
  (core func $log_l (canon lower (func $log) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $l (export "log" (func $log_l)))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "l" "log" (func $log (param i32 i32 i32)))
    (data (i32.const 128) "hello")
    (func (export "invoke") (param i32 i32) (result i32)
      (call $log (i32.const 2) (i32.const 128) (i32.const 5))
      (i32.store (i32.const 0) (i32.const 0))
      (i32.store (i32.const 4) (i32.const 128))
      (i32.store (i32.const 8) (i32.const 5))
      (i32.const 0)))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "l" (instance $l))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#;
    wat::parse_str(src).expect("fixture is valid WAT")
}

// ---- the default, through invocations ------------------------------------------------------------------

/// With no `RESTACT_QUOTA_*` set, a delivery billed to an account whose calls tally stands at 65536 is
/// refused `429` naming the owner's webhook account with a `Retry-After` no greater than 86400, while a
/// principal's 65537th call on the same host is admitted.
#[test]
fn with_no_quota_variable_a_delivery_past_65536_calls_is_refused_and_a_principals_call_is_not() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = Rig::new(be, stored, Quotas::from_lookup(&lookup(&[])));
        rig.quotas.seed_account_usage(&account(), 0, 65535);
        rig.deliver(&Principal::default(), account())
            .unwrap_or_else(|e| panic!("{n} the 65536th delivery is admitted: {e:?}"));
        let (status, detail, retry) =
            served(rig.deliver(&Principal::default(), account()).expect_err("the 65537th is refused"));
        assert_eq!(status, 429, "{n}");
        assert!(detail.contains("the owner's webhook account") && detail.contains("calls"), "{n} {detail}");
        assert!(retry.expect("Retry-After").parse::<u64>().expect("seconds") <= 86400, "{n}");

        rig.quotas.seed_account_usage(&CostAccount::principal("erin"), 0, 65536);
        rig.call(&who("erin")).unwrap_or_else(|e| panic!("{n} a principal's 65537th call is admitted: {e:?}"));
    }
}

/// The same with the fuel tally at 13107200000000.
#[test]
fn with_no_quota_variable_a_delivery_past_13107200000000_fuel_is_refused() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = Rig::new(be, stored, Quotas::from_lookup(&lookup(&[])));
        rig.quotas.seed_account_usage(&account(), 13_107_199_999_999, 1);
        rig.deliver(&Principal::default(), account())
            .unwrap_or_else(|e| panic!("{n} one unit under the cap is admitted: {e:?}"));
        rig.quotas.seed_account_usage(&account(), 13_107_200_000_000, 1);
        let (status, detail, retry) =
            served(rig.deliver(&Principal::default(), account()).expect_err("at the fuel cap"));
        assert_eq!(status, 429, "{n}");
        assert!(detail.contains("the owner's webhook account") && detail.contains("fuel"), "{n} {detail}");
        assert!(retry.expect("Retry-After").parse::<u64>().expect("seconds") <= 86400, "{n}");
        rig.quotas.seed_account_usage(&CostAccount::principal("erin"), 13_107_200_000_000, 1);
        rig.call(&who("erin")).unwrap_or_else(|e| panic!("{n} a principal has no fuel default: {e:?}"));
    }
}

/// `RESTACT_QUOTA_CALLS=5` caps a principal and the account at 5, and the account's fuel stays at its default.
#[test]
fn an_operators_calls_cap_binds_the_principal_and_the_account_alike() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let rig = Rig::new(be, stored, Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "5")])));
        for i in 0..5 {
            rig.deliver(&Principal::default(), account()).unwrap_or_else(|e| panic!("{n} delivery {i}: {e:?}"));
            rig.call(&who("erin")).unwrap_or_else(|e| panic!("{n} call {i}: {e:?}"));
        }
        assert!(
            matches!(rig.deliver(&Principal::default(), account()), Err(InvokeError::Quota(_))),
            "{n} the sixth delivery is refused"
        );
        assert!(
            matches!(rig.call(&who("erin")), Err(InvokeError::Quota(_))),
            "{n} the sixth principal call is refused"
        );

        let fresh = CostAccount::webhook("dana");
        rig.quotas.seed_account_usage(&fresh, 13_107_199_999_999, 0);
        rig.deliver(&Principal::default(), fresh.clone())
            .unwrap_or_else(|e| panic!("{n} fuel below its default is admitted: {e:?}"));
        rig.quotas.seed_account_usage(&fresh, 13_107_200_000_000, 0);
        assert!(
            matches!(rig.deliver(&Principal::default(), fresh), Err(InvokeError::Quota(h)) if h.dimension == "fuel"),
            "{n} the account's fuel is at its default"
        );
    }
}

/// `RESTACT_QUOTA_WINDOW_SECS=60` sets the account's window to 60 s, and a clock past it resets the tally.
/// With it unset and `RESTACT_QUOTA_CALLS` set, a principal's cap stays lifetime and the account's window is 86400 s.
#[test]
fn the_accounts_window_is_the_operators_else_a_day_and_a_principals_cap_stays_lifetime() {
    for (be, stored) in combos() {
        let n = format!("[{be:?}/{stored:?}]");
        let clock = ManualClock::new();
        let q = Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "1"), ("RESTACT_QUOTA_WINDOW_SECS", "60")]))
            .with_clock(clock.clone());
        let rig = Rig::new(be, stored, q);
        rig.deliver(&Principal::default(), account()).expect("first");
        let (_, _, retry) = served(rig.deliver(&Principal::default(), account()).expect_err("at the cap"));
        assert!(
            (1..=60).contains(&retry.expect("Retry-After").parse::<u64>().unwrap()),
            "{n} the account's window is 60 s"
        );
        clock.advance(std::time::Duration::from_secs(61));
        rig.deliver(&Principal::default(), account())
            .unwrap_or_else(|e| panic!("{n} a clock past the window resets the account: {e:?}"));

        let clock = ManualClock::new();
        let q = Quotas::from_lookup(&lookup(&[("RESTACT_QUOTA_CALLS", "1")])).with_clock(clock.clone());
        let rig = Rig::new(be, stored, q);
        rig.deliver(&Principal::default(), account()).expect("first");
        rig.call(&who("erin")).expect("first");
        let (_, _, retry) = served(rig.deliver(&Principal::default(), account()).expect_err("at the cap"));
        assert!(
            (1..=86400).contains(&retry.expect("Retry-After").parse::<u64>().unwrap()),
            "{n} the account's window is a day"
        );
        let (_, _, retry) = served(rig.call(&who("erin")).expect_err("at the cap"));
        assert_eq!(retry, None, "{n} a principal's cap is lifetime");
        clock.advance(std::time::Duration::from_secs(86401));
        rig.deliver(&Principal::default(), account())
            .unwrap_or_else(|e| panic!("{n} a day on the account is reset: {e:?}"));
        assert!(
            matches!(rig.call(&who("erin")), Err(InvokeError::Quota(_))),
            "{n} the principal's lifetime cap stands"
        );
    }
}
