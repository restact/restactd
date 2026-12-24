//! A worker over PostgreSQL that cannot restore everything it reads (#1769): an undecodable deployments row
//! (the whole list fails), a blob whose bytes were overwritten (integrity error) and a blob that is gone.
//! The worker is a real subprocess (`Be::Proc`). The answers are a retryable 503, never `Superseded`, and a
//! record whose code cannot be read keeps applying its declared property ACLs. They need `RESTACT_DATABASE_URL`
//! (a skip without one unless `RESTACT_TEST_REQUIRE_PG` is set). The in-process cells are in
//! `tests/fenced_record_tests.rs`; the multi-node cells (an owner healing a fenced verb, a reconcile lifting the
//! fence, a restarted server) are `pg_vcr_fenced_*` and `pg_vcr_restarted_*` in `tests/verb_section_pg_tests.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io;
use std::sync::Arc;

use tracing_subscriber::layer::SubscriberExt as _;

use super::webhook_replay_tests::with_scratch;
use super::{test_support, PgBackend, PgQuotaStore};
use crate::auth::Principal;
use crate::http_verb::webhook::account::CostAccount;
use crate::http_verb::webhook::account_tests::lookup;
use crate::quota::Quotas;
use crate::store::{AclRecord, PropertyDefRecord, Store};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::kill_on_drop::SpawnOwned as _;
use crate::wasm_exec::invoke_http_tests::{guest, PLAIN};
use crate::wasm_exec::webhook_account_tests::{served, Be, Rig};
use crate::wasm_exec::{InvokeError, VerbKind};

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

/// Run `body` on a plain thread (no runtime context, as the rig's blocking store calls need) over a scratch database.
fn on_scratch(what: &'static str, body: impl FnOnce(String) + Send + 'static) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(with_scratch(what, 1, |url| async move {
        // The body's thread draws its backends from the units `with_scratch` reserved, not from a second
        // reservation made while those are held: with more test threads than the gate has permits, every
        // test would hold one reservation and wait for another.
        let units = test_support::detach_scope();
        std::thread::spawn(move || {
            let _scope = units.map(test_support::scope);
            body(url)
        })
        .join()
        .unwrap_or_else(|p| std::panic::resume_unwind(p));
    }));
}

fn rig(be: Be, scratch: &str) -> (Rig, Arc<PgBackend>, Arc<dyn Store>) {
    let backend = test_support::backend(scratch).expect("connect the scratch backend");
    let store: Arc<dyn Store> = Arc::new(crate::pg::PgStore::from_backend_with_caps(backend.clone(), None, None));
    let q = Quotas::with_backend_lookup(Arc::new(PgQuotaStore::new(backend.clone())), &lookup(&[]));
    let rig = Rig::over(be, store.clone(), tempfile::tempdir().expect("tempdir"), Some(scratch), q);
    (rig, backend, store)
}

fn sql(b: &Arc<PgBackend>, stmt: &'static str, bind: Option<String>) {
    let pool = b.pool();
    b.block(async move {
        let q = sqlx::query(stmt);
        let q = if let Some(s) = bind { q.bind(s) } else { q };
        q.execute(&pool).await.map_err(io::Error::other)?;
        Ok(())
    })
    .expect("sql");
}

fn deliver(rig: &Rig) -> InvokeError {
    rig.deliver(&Principal::default(), CostAccount::webhook("alice"))
        .err()
        .unwrap_or_else(|| panic!("failed: the verb ran although its deployments could not be restored"))
}

/// An undecodable row fails the worker's whole `deployments()` read. The worker replies (it does not exit),
/// the answer is a retryable store fault, and a second delivery is answered the same way, so the first one
/// did not consume anything.
#[test]
fn pg_fr_a_worker_with_an_undecodable_deployments_row_answers_busy_not_superseded() {
    on_scratch("pg_fr_undecodable_row", |scratch| {
        let (rig, backend, _store) = rig(Be::Proc, &scratch);
        sql(&backend, "INSERT INTO deployments (route, record) VALUES ('zz/unreadable:x', '{\"route\":\"zz/unreadable:x\"}'::jsonb)", None);
        for n in 1..=2 {
            let e = deliver(&rig);
            assert!(
                !matches!(e, InvokeError::Superseded(_)),
                "failed: delivery {n}: a store fault answered as a redeploy: {e:?}"
            );
            let (status, detail, retry) = served(e);
            assert_eq!(status, 503, "failed: delivery {n}: expected 503");
            assert_eq!(detail, crate::wasm_exec::LIST_FAULT_DETAIL, "failed: delivery {n}: names the list");
            assert_eq!(retry.as_deref(), Some("1"), "failed: delivery {n}: the fault is retryable");
        }
    });
}

/// A copy of the rig's record under `zz/unreadable:x`, damaged by `patch`: the worker must answer as above.
fn a_worker_answers_busy_beside_a_damaged_copy(what: &'static str, patch: &'static str) {
    on_scratch(what, move |scratch| {
        let (rig, backend, _store) = rig(Be::Proc, &scratch);
        sql(
            &backend,
            "INSERT INTO deployments (route, record) SELECT 'zz/unreadable:x', record || $1::jsonb FROM deployments LIMIT 1",
            Some(patch.to_string()),
        );
        let (status, detail, retry) = served(deliver(&rig));
        assert_eq!(status, 503, "failed: expected 503");
        assert_eq!(detail, crate::wasm_exec::LIST_FAULT_DETAIL, "failed: names the list");
        assert_eq!(retry.as_deref(), Some("1"), "failed: the fault is retryable");
    });
}

#[test]
fn pg_fr_a_worker_with_a_string_for_fuel_answers_busy() {
    a_worker_answers_busy_beside_a_damaged_copy("pg_fr_bad_fuel", r#"{"route":"zz/unreadable:x","fuel":"x"}"#);
}

#[test]
fn pg_fr_a_worker_with_an_unknown_kind_answers_busy() {
    a_worker_answers_busy_beside_a_damaged_copy("pg_fr_bad_kind", r#"{"route":"zz/unreadable:x","kind":"actoin"}"#);
}

// Not `sha256`: the table's trigger refuses one that names no blob.
const SET_FUEL: &str = "UPDATE deployments SET record = jsonb_set(record, '{fuel}', '\"x\"') WHERE route = $1";
const SET_KIND: &str = "UPDATE deployments SET record = jsonb_set(record, '{kind}', '\"actoin\"') WHERE route = $1";
const SET_HISTORY_KIND: &str = "UPDATE deployments SET record = jsonb_set(record, '{history}', jsonb_build_array(\
     jsonb_build_object('sha256', record->>'sha256', 'kind', 'actoin', 'superseded_at_unix', 1))) WHERE route = $1";

fn raw_row(b: &Arc<PgBackend>, route: &str) -> String {
    let (pool, route) = (b.pool(), route.to_string());
    b.block(async move {
        sqlx::query_scalar::<_, String>("SELECT record::text FROM deployments WHERE route = $1")
            .bind(route)
            .fetch_one(&pool)
            .await
            .map_err(io::Error::other)
    })
    .expect("the row is there")
}

/// Every read that parses the record column refuses, names the log target and no stored text, and leaves the row.
/// Only the guest log target gets the route and the bad value.
fn every_record_read_refuses(what: &'static str, damage: &'static str) {
    on_scratch(what, move |scratch| {
        let (rig, backend, store) = rig(Be::InProc, &scratch);
        sql(&backend, damage, Some(rig.route.clone()));
        let before = raw_row(&backend, &rig.route);
        let object = rig.route.split(':').next().expect("object part");
        let reads: [(&str, &dyn Fn() -> io::Result<()>); 3] = [
            ("deployments", &|| store.deployments().map(drop)),
            ("deployment", &|| store.deployment(&rig.route).map(drop)),
            ("deployments_anchored_under", &|| store.deployments_anchored_under(object).map(drop)),
        ];
        for (read, call) in reads {
            let layer = CaptureLayer::new();
            let result = tracing::subscriber::with_default(tracing_subscriber::registry().with(layer.clone()), call);
            if damage != SET_FUEL {
                let naming: Vec<String> = layer
                    .events()
                    .into_iter()
                    .filter(|e| e.fields.values().any(|v| v.contains(&rig.route) || v.contains("actoin")))
                    .map(|e| e.target)
                    .collect();
                assert_eq!(naming, [crate::telemetry::facade::TARGET_GUEST_WASM], "failed: {read} log lines");
            }
            let text = result.err().unwrap_or_else(|| panic!("failed: {read} read the damaged record")).to_string();
            assert!(!text.contains(&rig.route) && !text.contains("actoin"), "failed: {read} echoes the row: {text}");
            if damage != SET_FUEL {
                assert!(
                    text.contains(crate::telemetry::facade::TARGET_GUEST_WASM),
                    "failed: {read} does not name the log target: {text}"
                );
            }
        }
        assert_eq!(raw_row(&backend, &rig.route), before, "failed: a read changed the row");
    });
}

#[test]
fn pg_fr_reads_refuse_a_string_for_fuel() {
    every_record_read_refuses("pg_fr_reads_fuel", SET_FUEL);
}

#[test]
fn pg_fr_reads_refuse_an_unknown_kind() {
    every_record_read_refuses("pg_fr_reads_kind", SET_KIND);
}

#[test]
fn pg_fr_reads_refuse_an_unknown_kind_in_history() {
    every_record_read_refuses("pg_fr_reads_history", SET_HISTORY_KIND);
}

/// A reconcile over a damaged row keeps what it holds (the damaged verb as it was, and a verb whose row is gone),
/// and neither it nor a property write touches the row.
fn a_reconcile_keeps_its_entries(what: &'static str, damage: &'static str) {
    on_scratch(what, move |scratch| {
        let (rig, backend, _store) = rig(Be::InProc, &scratch);
        let function = "zzk/fn:read".to_string();
        let opts = crate::tests::link_at_deploy_tests::opts(VerbKind::Function, false, false);
        rig.exec.deploy(&function, &guest(false, PLAIN), opts).expect("deploys the function");
        sql(&backend, damage, Some(function.clone()));
        sql(&backend, "DELETE FROM deployments WHERE route = $1", Some(rig.route.clone()));
        let before = raw_row(&backend, &function);
        rig.exec.reload_all();
        let kind = rig.exec.verb_info(&function).expect("failed: the entry was dropped").kind;
        assert_eq!(kind, VerbKind::Function, "failed: the reconcile took the damaged record");
        assert!(rig.exec.verb_info(&rig.route).is_some(), "failed: the reconcile did not stop at the damaged row");
        let written = matches!(rig.exec.set_properties(&function, Vec::new(), None, None), Some(Ok(_)));
        assert!(!written, "failed: a write was accepted over the damaged record");
        assert_eq!(raw_row(&backend, &function), before, "failed: the row was rewritten");
    });
}

#[test]
fn pg_fr_a_reconcile_keeps_its_entries_over_a_string_for_fuel() {
    a_reconcile_keeps_its_entries("pg_fr_reconcile_fuel", SET_FUEL);
}

#[test]
fn pg_fr_a_reconcile_keeps_its_entries_over_an_unknown_kind() {
    a_reconcile_keeps_its_entries("pg_fr_reconcile_kind", SET_KIND);
}

/// The server's own boot, as a process: it refuses, and only the guest log line names the record.
#[test]
fn pg_fr_boot_refuses_an_unknown_kind_and_names_the_record_on_the_guest_log_only() {
    let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return;
    };
    on_scratch("pg_fr_boot_kind", move |scratch| {
        let (rig, backend, _store) = rig(Be::InProc, &scratch);
        sql(&backend, SET_KIND, Some(rig.route.clone()));
        let before = raw_row(&backend, &rig.route);
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("stderr");
        let mut child = std::process::Command::new(&host)
            .env("RESTACT_DATABASE_URL", &scratch)
            .env("RESTACT_PG_ALLOW_PLAINTEXT", "1")
            .env("RESTACT_IDENTITY_DISCLOSE_REAL", "1")
            .env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_LOG_FORMAT", "json")
            .env("RESTACT_SEED_DIRS", "")
            .env_remove("RESTACT_DATA_DIR")
            .env_remove("RESTACT_ISOLATION")
            .env_remove("RESTACT_LOG")
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(&log).expect("log file"))
            .spawn_owned()
            .expect("spawn restactd");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let status = loop {
            if let Some(s) = child.try_wait().expect("try_wait") {
                break Some(s);
            }
            if std::time::Instant::now() > end {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        let stderr = std::fs::read_to_string(&log).expect("stderr");
        let status = status.unwrap_or_else(|| panic!("failed: the host did not refuse to boot; stderr:\n{stderr}"));
        assert!(!status.success(), "failed: exit {status}; stderr:\n{stderr}");
        assert!(
            stderr.contains("fatal: identity key: invalid deployments record"),
            "failed: refused for another reason:\n{stderr}"
        );
        let naming: Vec<&str> = stderr.lines().filter(|l| l.contains(&rig.route) || l.contains("actoin")).collect();
        assert_eq!(naming.len(), 1, "failed: want one line naming the record; stderr:\n{stderr}");
        let line: serde_json::Value = serde_json::from_str(naming[0]).expect("a JSON log line");
        assert_eq!(line["target"], crate::telemetry::facade::TARGET_GUEST_WASM, "failed: {line}");
        assert!(naming[0].contains(&format!("route '{}', field kind, value 'actoin'", rig.route)), "failed: {line}");
        assert_eq!(raw_row(&backend, &rig.route), before, "failed: the boot changed the row");
    });
}

/// The blob's bytes overwritten: the worker's read fails verification, which no retry clears. The verb answers 503
/// with no retry hint, and another verb whose blob reads fine still runs.
#[test]
fn pg_fr_a_worker_with_an_overwritten_blob_answers_busy_and_other_routes_run() {
    on_scratch("pg_fr_overwritten_blob", |scratch| {
        let (rig, backend, store) = rig(Be::Proc, &scratch);
        let other = "fr2/main:run".to_string();
        let opts = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
        rig.exec.deploy(&other, &guest(false, &format!("(nop) {PLAIN}")), opts).expect("deploys the second verb");
        let sha = store.deployment(&rig.route).unwrap().expect("record").sha256;
        sql(&backend, "UPDATE blobs SET bytes = '\\x00'::bytea WHERE sha256 = $1", Some(sha));
        let e = deliver(&rig);
        assert!(
            !matches!(e, InvokeError::Superseded(_)),
            "failed: a blob that cannot be read answered as a redeploy: {e:?}"
        );
        let (status, _d, retry) = served(e);
        assert_eq!(status, 503, "failed: an unreadable blob answers 503");
        assert_eq!(retry, None, "failed: damaged bytes are not retryable");
        let ok = rig.exec.invoke(&other, None, &who("bob"), Vec::new());
        assert!(ok.is_ok(), "failed: a verb whose blob reads fine must still run: {ok:?}");
    });
}

/// A missing blob answers 503 with no retry hint (it needs an operator).
#[test]
fn pg_fr_a_worker_with_a_missing_blob_answers_unavailable_without_a_retry_hint() {
    on_scratch("pg_fr_missing_blob", |scratch| {
        let (rig, backend, store) = rig(Be::Proc, &scratch);
        let sha = store.deployment(&rig.route).unwrap().expect("record").sha256;
        sql(&backend, "DELETE FROM blobs WHERE sha256 = $1", Some(sha));
        let e = deliver(&rig);
        let (status, _d, retry) = served(e);
        assert_eq!(status, 503, "failed: a missing blob answers 503");
        assert_eq!(retry, None, "failed: a missing blob has no retry hint");
    });
}

/// The ACL case: alice declares `secret` owner-only on a verb whose blob then disappears. Under process
/// isolation another principal's verb must still not read it (get-at).
#[test]
fn pg_fr_a_declared_owner_only_property_stays_hidden_when_the_declaring_blob_is_gone() {
    use crate::tests::grants_tests::uniq;
    let probe_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm");
    let wc_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/word-count/target/wasm32-wasip1/release/word_count.wasm");
    let (Ok(probe), Ok(wc)) = (std::fs::read(probe_path), std::fs::read(wc_path)) else {
        crate::tests::require_artifact::missing(
            crate::tests::require_artifact::Artifact::Demo,
            "obj_probe.wasm / word_count.wasm",
        );
        return;
    };
    on_scratch("pg_fr_acl", move |scratch| {
        let (rig, backend, store) = rig(Be::Proc, &scratch);
        let root = format!("frpg{}", uniq("v").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>());
        let mut declaring = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
        declaring.policy = crate::policy::Policy::default_for("alice");
        let open = format!("{root}/{{id}}:open");
        rig.exec.deploy(&open, &wc, declaring).expect("deploy the declaring verb");
        let mut probing = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, true);
        probing.policy = crate::policy::Policy::default_for("bob");
        let probe_route = format!("{root}p/{{id}}:probe");
        rig.exec.deploy(&probe_route, &probe, probing).expect("deploy the probe");
        let prop = PropertyDefRecord {
            name: "secret".into(),
            scope: "instance".into(),
            final_: false,
            ty: None,
            default: None,
            inherit: false,
            acl: AclRecord { read: vec!["owner".into()], write: vec!["owner".into()] },
        };
        rig.exec
            .set_properties(&open, vec![prop], Some("alice".into()), None)
            .expect("the verb exists")
            .expect("declare");
        let mut attrs = std::collections::BTreeMap::new();
        attrs.insert("secret".to_string(), serde_json::Value::from("S3CRET-1769"));
        attrs.insert("note".to_string(), serde_json::Value::from("open"));
        attrs.insert("$owner".to_string(), serde_json::Value::from("alice"));
        store.put_attrs(&format!("{root}/1"), &attrs).expect("seed the object");
        let ask = |who_: &str| {
            rig.exec.invoke(
                &format!("{root}p/1:probe"),
                None,
                &who(who_),
                format!("getat {root}/1 secret").into_bytes(),
            )
        };
        assert_eq!(
            ask("bob").map(|b| String::from_utf8_lossy(&b).to_string()).ok().as_deref(),
            Some("<none>"),
            "control: the worker hides it while every blob reads"
        );
        let sha = store.deployment(&open).unwrap().expect("record").sha256;
        sql(&backend, "DELETE FROM blobs WHERE sha256 = $1", Some(sha));
        let got = ask("bob").map(|b| String::from_utf8_lossy(&b).to_string());
        assert!(
            !matches!(&got, Ok(v) if v.contains("S3CRET-1769")),
            "failed: a worker that could not read the declaring blob served an owner-only property: {got:?}"
        );
        let ok = ask("bob");
        assert!(ok.is_ok(), "failed: the probe's own blob reads fine, so the verb runs: {ok:?}");
    });
}

/// The isolation worker's restore over PostgreSQL reads no component bodies either: the cost the measurement
/// found (a read per distinct deployed blob, per call) is on this backend. Counted at the store seam.
#[test]
fn pg_fr_an_isolation_worker_restore_reads_no_component_bodies() {
    use crate::tests::restore_blob_read_tests::{build, deploy_all, HEADER_BOUND, N};
    on_scratch("pg_fr_restore_reads", |scratch| {
        let backend = test_support::backend(&scratch).expect("connect the scratch backend");
        let store: Arc<dyn Store> = Arc::new(crate::pg::PgStore::from_backend_with_caps(backend, None, None));
        deploy_all(&store);
        let counting = crate::tests::blob_read_tests::CountingStore::new(store);
        let exec = build(counting.clone(), crate::wasm_exec::StoreRole::IsolationWorker);
        assert_eq!(exec.descriptors().len(), N, "control: every record restored");
        let bound = HEADER_BOUND * N as u64;
        assert!(
            counting.bytes_read() <= bound,
            "a worker restore of {N} distinct components read {} blob bytes (bound {bound})",
            counting.bytes_read()
        );
    });
}
