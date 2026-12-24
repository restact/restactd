//! A stored verb record whose `kind` is neither `function` nor `action` is a malformed record: the store refuses
//! it without rewriting it. The error names the log target; only that target names the record (ADR-0100 D10).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use serde_json::{json, Value};
use tracing_subscriber::layer::SubscriberExt as _;

use crate::auth::Principal;
use crate::store::{FsStore, Store};
use crate::telemetry::facade::TARGET_GUEST_WASM;
use crate::telemetry::test_capture::CaptureLayer;
use crate::wasm_exec::{VerbKind, WasmtimeExecutor};

const ROUTE: &str = "zzkind/route:go";

fn record(route: &str, kind: &str) -> Value {
    json!({"route": route, "kind": kind, "sha256": "h1", "fuel": 1, "memory_bytes": 2, "wall_clock_ms": 3,
           "owner": "anonymous"})
}

/// A data directory whose manifest holds `records`, beside the files a real store made.
fn manifest_of(records: Vec<Value>) -> (tempfile::TempDir, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    FsStore::open(dir.path()).unwrap();
    let bytes = serde_json::to_vec_pretty(&Value::Array(records)).unwrap();
    std::fs::write(dir.path().join("deployments.json"), &bytes).unwrap();
    (dir, bytes)
}

/// `(target, every field)` of each event `f` emits.
fn events_of<T>(f: impl FnOnce() -> T) -> (T, Vec<(String, String)>) {
    let layer = CaptureLayer::new();
    let out = tracing::subscriber::with_default(tracing_subscriber::registry().with(layer.clone()), f);
    let events = layer
        .events()
        .into_iter()
        .map(|e| (e.target, e.fields.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ")))
        .collect();
    (out, events)
}

/// What is wrong with the refusal of `value`, stored in `field` of `bad`; empty when nothing is.
fn refusal_faults(field: &str, value: &str, bad: Value) -> Vec<String> {
    let (dir, before) = manifest_of(vec![bad]);
    let (opened, events) = events_of(|| FsStore::open(dir.path()).map(drop));
    let mut faults = Vec::new();
    let mut need = |ok: bool, what: String| {
        if !ok {
            faults.push(what);
        }
    };
    need(std::fs::read(dir.path().join("deployments.json")).unwrap() == before, "the manifest changed".into());
    let Err(e) = opened else {
        need(false, "the store opened".into());
        return faults;
    };
    let text = e.to_string();
    need(e.kind() == std::io::ErrorKind::InvalidData, format!("kind {:?}", e.kind()));
    need(text.contains(TARGET_GUEST_WASM), format!("the error does not name the log target: {text}"));
    need(text.contains("line") && text.contains("column"), format!("the error has no position: {text}"));
    // The part of the value that would show it leaked: a long one by a run, a forged line by its second half.
    let marker = match value {
        "" => None,
        v if v.len() > 100 => Some("xxxxxxxx"),
        v if v.contains('\n') => Some("forged"),
        v => Some(v),
    };
    need(!text.contains(ROUTE), format!("the error holds the route: {text}"));
    need(marker.is_none_or(|m| !text.contains(m)), format!("the error holds the value: {text}"));
    let naming: Vec<&(String, String)> =
        events.iter().filter(|(_, t)| t.contains(ROUTE) || marker.is_some_and(|m| t.contains(m))).collect();
    need(naming.len() == 1, format!("want one event naming the record, got {naming:?}"));
    if let [(target, line)] = naming.as_slice() {
        need(target == TARGET_GUEST_WASM, format!("named on {target}"));
        need(line.contains(&format!("route '{ROUTE}', field {field}, value '")), format!("route and field: {line}"));
        need(!line.contains('\n'), format!("a raw newline: {line:?}"));
        if value.len() > 100 {
            need(line.contains("xxxxxxxx…'") && !line.contains(&"x".repeat(1000)), "the value is not cut".into());
        } else {
            let escaped = crate::egress::escape_field(value);
            need(line.contains(&format!("value '{escaped}'")), format!("no escaped value {escaped:?}: {line}"));
        }
    }
    faults
}

#[test]
fn fs_open_refuses_an_unknown_kind_and_names_the_record_on_the_guest_log_only() {
    let long = "x".repeat(5000);
    let mut failures = Vec::new();
    for value in ["zzactoin", "Function", "", long.as_str(), "ac\nfatal forged"] {
        let shown: String = value.chars().take(20).collect();
        for f in refusal_faults("kind", value, record(ROUTE, value)) {
            failures.push(format!("{shown:?}: {}", f.chars().take(300).collect::<String>()));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// A history entry holds a kind too, and the record it belongs to is the one named.
#[test]
fn fs_open_refuses_an_unknown_kind_in_a_history_entry() {
    let mut rec = record(ROUTE, "action");
    rec["history"] = json!([{"sha256": "h0", "kind": "zzactoin", "superseded_at_unix": 1}]);
    let failures = refusal_faults("history[0].kind", "zzactoin", rec);
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// A repeated key hides the bad value from the plain re-read, so no line is logged and the error promises none.
#[test]
fn fs_open_promises_no_log_line_when_it_cannot_name_the_record() {
    let (dir, _) = manifest_of(Vec::new());
    let twice = r#""kind":"zzactoin","kind":"action""#;
    let text = record(ROUTE, "zzactoin").to_string().replace(r#""kind":"zzactoin""#, twice);
    assert!(text.contains(twice), "control: {text}");
    std::fs::write(dir.path().join("deployments.json"), format!("[{text}]")).unwrap();
    let (opened, events) = events_of(|| FsStore::open(dir.path()).map(drop));
    let e = opened.expect_err("an unknown kind is refused").to_string();
    assert!(e.contains("neither 'function' nor 'action'"), "refused for another reason: {e}");
    assert!(!e.contains(TARGET_GUEST_WASM) && !e.contains("zzactoin") && !e.contains(ROUTE), "{e}");
    assert!(!events.iter().any(|(_, t)| t.contains("zzactoin") || t.contains(ROUTE)), "{events:?}");
}

/// Comparison: the rule an unknown kind follows.
#[test]
fn fs_open_refuses_a_number_for_sha256_and_loads_healthy_records() {
    let mut bad = record(ROUTE, "action");
    bad["sha256"] = json!(5);
    let (dir, before) = manifest_of(vec![bad]);
    let e = FsStore::open(dir.path()).map(drop).expect_err("a number for sha256 is malformed");
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(std::fs::read(dir.path().join("deployments.json")).unwrap(), before);

    let mut with_history = record("zzkind/h:go", "function");
    with_history["history"] = json!([{"sha256": "h0", "kind": "action", "superseded_at_unix": 1}]);
    let (dir, _) = manifest_of(vec![record(ROUTE, "action"), with_history]);
    assert_eq!(FsStore::open(dir.path()).expect("healthy records load").deployments().unwrap().len(), 2);
}

/// Edit the stored record of `route` behind the running host's back.
fn damage(manifest: &std::path::Path, route: &str, field: &str, value: Value) -> Vec<u8> {
    let mut v: Value = serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
    let rec = v.as_array_mut().unwrap().iter_mut().find(|r| r["route"] == route).expect("the stored record");
    rec[field] = value;
    let bytes = serde_json::to_vec(&v).unwrap();
    std::fs::write(manifest, &bytes).unwrap();
    bytes
}

/// What a running host answers once its manifest is damaged: a call (through a real worker when `worker`), and
/// whether a property write was accepted and left the file alone. `None` without the restactd binary.
fn running_host(worker: bool, field: &str, value: Value) -> Option<(String, bool, bool)> {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::store::fs_store_root(dir.path());
    let store: Arc<dyn Store> = Arc::new(FsStore::open(root.clone()).unwrap());
    let inner = WasmtimeExecutor::new(store).unwrap();
    let exec: Arc<dyn crate::executors::Executor> = if worker {
        let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
            return None;
        };
        let path = dir.path().to_str().unwrap().to_string();
        let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(path)).unwrap();
        pe.set_confinement(None);
        pe.with_test_compile_child();
        pe.set_exe(host);
        Arc::new(pe)
    } else {
        Arc::new(inner)
    };
    let route = "zzkind:run";
    let code = crate::tests::restore_blob_read_tests::padded(1);
    exec.deploy(route, &code, crate::tests::restore_blob_read_tests::opts()).expect("deploy");
    let call = || exec.invoke(route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
    assert!(call().is_ok(), "control: the verb runs before the damage");
    let manifest = root.join("deployments.json");
    let damaged = damage(&manifest, route, field, value);
    let answer = format!("{:?}", call().map(drop));
    let written = matches!(exec.set_properties(route, Vec::new(), None, None), Some(Ok(_)));
    Some((answer, written, std::fs::read(&manifest).unwrap() == damaged))
}

#[test]
fn a_write_on_a_running_host_does_not_rewrite_a_record_with_an_unknown_kind() {
    let (_, written, unchanged) = running_host(false, "sha256", json!(5)).expect("in-process needs no binary");
    assert!(!written && unchanged, "control: a number for sha256 refuses the write");
    let (_, written, unchanged) = running_host(false, "kind", json!("actoin")).expect("in-process needs no binary");
    assert!(!written, "the write was accepted over a record with an unknown kind");
    assert!(unchanged, "the manifest was rewritten");
}

#[test]
fn a_worker_answers_an_unknown_kind_as_it_answers_a_number_for_sha256() {
    let Some((want, _, want_unchanged)) = running_host(true, "sha256", json!(5)) else { return };
    assert!(want.starts_with("Err") && want_unchanged, "control: the worker refuses a number for sha256: {want}");
    let (got, _, unchanged) = running_host(true, "kind", json!("actoin")).expect("the binary was there");
    assert_eq!(got, want, "a call answered differently for an unknown kind");
    assert!(unchanged, "the manifest was rewritten");
}
