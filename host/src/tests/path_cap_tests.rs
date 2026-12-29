//! An object path is at most 1024 bytes, the same bound as an event topic, so every addressable
//! path is also a valid topic and every key derived from it (the replay-floor tombstone, the
//! marker rows) fits every store. A longer path is `400 invalid-input` whose detail names the
//! cap, on the data plane (GET/PUT/PATCH/DELETE), on a `:verb` route bound to an object, and on
//! the verb tier's `set-at` / `set-bytes-at` (reads see nothing, as for any unaddressable path).
//!
//! Every behaviour cell loops [`backends`] (Mem, Fs and, under `--features postgres` with
//! `RESTACT_DATABASE_URL`, PostgreSQL), and every refusal has a control at exactly the cap on the
//! same store: create, change, event, delete, for a plain object and for an anchor (one with its
//! own `$policy`). The verb-tier cells need the obj-probe artifact and skip without it.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;

use crate::app_state::AppState;
use crate::tests::anchored_definitions_tests::{raw, R};
use crate::tests::grants_tests::{backends, state_on, token};
use crate::wasm_exec::is_addressable_object_path;

const CAP: usize = 1024;

fn tag() -> String {
    crate::tests::ancestry_guard_tests::tag()
}

/// An ASCII path under `t` of exactly `len` bytes: 64-byte segments after a first segment that
/// takes the remainder, so no segment nears a file-name limit and none is empty.
fn path_of(t: &str, len: usize) -> String {
    let rest = len - t.len();
    let (full, pad) = (rest / 64, rest % 64);
    let mut p = format!("{t}{}", "x".repeat(pad));
    for _ in 0..full {
        p.push('/');
        p.push_str(&"y".repeat(63));
    }
    assert_eq!(p.len(), len);
    p
}

// ---- the validator -------------------------------------------------------------------------------

#[test]
fn the_validator_accepts_1024_bytes_and_refuses_1025() {
    assert!(is_addressable_object_path(&"a".repeat(CAP)));
    assert!(!is_addressable_object_path(&"a".repeat(CAP + 1)));
    let multi = format!("{}/{}", "a".repeat(500), "b".repeat(CAP - 501));
    assert_eq!(multi.len(), CAP);
    assert!(is_addressable_object_path(&multi));
    assert!(!is_addressable_object_path(&format!("{multi}b")));
    // Control: the other rules are unchanged.
    assert!(is_addressable_object_path("things/1"));
    assert!(!is_addressable_object_path(""));
    assert!(!is_addressable_object_path("a//b"));
    assert!(!is_addressable_object_path("a/@b"));
}

/// The cap is in bytes: 512 two-byte characters fit, 513 do not although 513 < 1024 characters.
#[test]
fn the_cap_counts_bytes_not_characters() {
    assert!(is_addressable_object_path(&"é".repeat(512)));
    assert!(!is_addressable_object_path(&"é".repeat(513)));
    assert!(is_addressable_object_path(&format!("{}é", "a".repeat(CAP - 2))));
    assert!(!is_addressable_object_path(&format!("{}é", "a".repeat(CAP - 1))));
    assert!(is_addressable_object_path(&"€".repeat(341)), "1023 bytes");
    assert!(!is_addressable_object_path(&"€".repeat(342)), "1026 bytes");
}

/// Every path validator agrees on the cap.
#[test]
fn the_mirror_validators_enforce_the_same_cap() {
    assert!(crate::reown::is_object_path(&"a".repeat(CAP)));
    assert!(!crate::reown::is_object_path(&"a".repeat(CAP + 1)));
    assert!(crate::egress::valid_object_path(&"a".repeat(CAP)));
    assert!(!crate::egress::valid_object_path(&"a".repeat(CAP + 1)));
    assert_eq!(crate::events::MAX_TOPIC_BYTES, CAP);
}

// ---- the data plane ------------------------------------------------------------------------------

fn assert_cap_refusal(n: &str, what: &str, r: &R) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {what}: {}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "[{n}] {what}: {}", r.text);
    assert!(r.text.contains("1024"), "[{n}] {what}: the detail must name the cap: {}", r.text);
    assert!(r.text.len() < 600, "[{n}] {what}: the refusal must not echo the path: {} bytes", r.text.len());
}

/// The state of `state_on` plus its executor, whose bus carries the lifecycle events.
fn state_and_exec(store: Arc<dyn crate::store::Store>) -> (Arc<AppState>, Arc<crate::wasm_exec::WasmtimeExecutor>) {
    let exec = Arc::new(crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor"));
    let st = crate::tests::http_tests::mk_state(
        exec.clone(),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    (Arc::new(st), exec)
}

fn exists(st: &Arc<AppState>, path: &str) -> bool {
    !st.store.get_attrs(path).expect("get_attrs").is_empty()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_over_the_cap_is_refused_for_every_data_plane_method() {
    for b in backends() {
        let n = b.name;
        let (st, exec) = state_and_exec(b.store.clone());
        let tok = token("alice");
        let t = tag();
        let long = path_of(&t, CAP + 1);
        let json = Some("application/json");
        // A stored row at the over-long path (past every gate) must be neither read, changed nor removed.
        let mut seeded = std::collections::BTreeMap::new();
        seeded.insert("k".to_string(), serde_json::Value::from("secretval"));
        seeded.insert("$owner".to_string(), serde_json::Value::from("alice"));
        st.store.put_attrs(&long, &seeded).expect("seed");
        for (method, ctype, body) in [
            ("GET", None, ""),
            ("PUT", json, r#"{"k":"new"}"#),
            ("PATCH", json, r#"{"k":"new"}"#),
            ("DELETE", None, ""),
        ] {
            let r = raw(&st, method, &format!("/act/{long}"), Some(&tok), ctype, body).await;
            assert_cap_refusal(n, &format!("{method} at {} bytes", long.len()), &r);
            assert!(!r.text.contains("secretval"), "[{n}] {method}: leaked stored data");
        }
        // A refused DELETE publishes no lifecycle event (no spurious onDelete per attempt).
        let (replay, _rx) = exec.event_bus().subscribe(&long, 0);
        assert!(
            replay.is_empty(),
            "[{n}] a refused request published events: {:?}",
            replay.iter().map(|e| e.name.clone()).collect::<Vec<_>>()
        );
        let after = st.store.get_attrs(&long).expect("attrs");
        assert_eq!(after.get("k").and_then(|v| v.as_str()), Some("secretval"), "[{n}] the seeded row is untouched");
        st.store.delete_attrs(&long).ok();

        // A fresh PUT stores nothing.
        let fresh = path_of(&format!("{t}f"), CAP + 1);
        let r = raw(&st, "PUT", &format!("/act/{fresh}"), Some(&tok), json, r#"{"k":"new"}"#).await;
        assert_cap_refusal(n, "fresh PUT", &r);
        assert!(!exists(&st, &fresh), "[{n}] nothing stored");

        // Far over the cap, and as a binary PUT.
        let huge = path_of(&format!("{t}h"), 4 * CAP);
        let r = raw(&st, "PUT", &format!("/act/{huge}"), Some(&tok), json, r#"{"k":"new"}"#).await;
        assert_cap_refusal(n, "PUT at 4096 bytes", &r);
        let r = raw(&st, "PUT", &format!("/act/{fresh}"), Some(&tok), Some("image/png"), "bytes").await;
        assert_cap_refusal(n, "binary PUT", &r);

        // Control: the same shape one byte under the refusal is served.
        let ok = path_of(&format!("{t}ok"), CAP);
        let r = raw(&st, "PUT", &format!("/act/{ok}"), Some(&tok), json, r#"{"k":"v"}"#).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] control PUT at the cap: {}", r.text);
        let r = raw(&st, "GET", &format!("/act/{ok}"), Some(&tok), None, "").await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control GET at the cap: {}", r.text);
    }
}

/// 1025 bytes by way of multi-byte characters: 600 of them, 1205 bytes with separators.
#[tokio::test(flavor = "multi_thread")]
async fn a_multibyte_path_is_capped_in_bytes_over_http() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let tok = token("alice");
        let seg = "%C3%A9".repeat(100);
        let uri = format!("/act/{}/{seg}/{seg}/{seg}/{seg}/{seg}/{seg}", tag());
        let r = raw(&st, "PUT", &uri, Some(&tok), Some("application/json"), r#"{"k":"v"}"#).await;
        assert_cap_refusal(n, "PUT of 600 two-byte characters", &r);
        // 4 segments of 100 two-byte characters are 800 bytes, plus the tag and separators: under the cap.
        let ok = format!("/act/{}/{seg}/{seg}/{seg}/{seg}", tag());
        let r = raw(&st, "PUT", &ok, Some(&tok), Some("application/json"), r#"{"k":"v"}"#).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] control under the cap: {}", r.text);
    }
}

/// At exactly the cap, on every store: create, event, change, delete (a plain object and an anchor).
#[tokio::test(flavor = "multi_thread")]
async fn a_path_of_exactly_the_cap_lives_a_full_life_on_every_store() {
    for b in backends() {
        let n = b.name;
        let (st, exec) = state_and_exec(b.store.clone());
        let tok = token("alice");
        let t = tag();
        let json = Some("application/json");
        let anchor = r#"{"k":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#;
        for (kind, first, second) in [("plain", r#"{"k":"1"}"#, r#"{"k":"2"}"#), ("anchor", anchor, r#"{"k":"2"}"#)] {
            for len in [CAP, 1000, 80] {
                let path = path_of(&format!("{t}{kind}"), len);
                let uri = format!("/act/{path}");
                let what = format!("{kind} at {len} bytes");
                let r = raw(&st, "PUT", &uri, Some(&tok), json, first).await;
                assert_eq!(r.status, StatusCode::CREATED, "[{n}] create {what}: {}", r.text);
                let r = raw(&st, "PUT", &uri, Some(&tok), json, second).await;
                assert!(r.status.is_success(), "[{n}] change {what}: {} {}", r.status, r.text);
                let r = raw(&st, "GET", &uri, Some(&tok), None, "").await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] read {what}: {}", r.text);
                let r = raw(&st, "DELETE", &uri, Some(&tok), None, "").await;
                assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] delete {what}: {}", r.text);
                assert!(!exists(&st, &path), "[{n}] {what} is gone");
                let r = raw(&st, "GET", &uri, Some(&tok), None, "").await;
                assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] read after delete {what}: {}", r.text);
                // The lifecycle events reach the topic named by the very same path (it is a valid topic).
                let (replay, _rx) = exec.event_bus().subscribe(&path, 0);
                let names: Vec<&str> = replay.iter().map(|e| e.name.as_str()).collect();
                assert_eq!(names, vec!["onCreate", "onChange", "onDelete"], "[{n}] events for {what}");
            }
        }
    }
}

// ---- verb routes bound to an object ---------------------------------------------------------------

const PROBE_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";

fn have_probe() -> Option<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PROBE_REL);
    match std::fs::read(&p) {
        Ok(b) => Some(b),
        Err(_) => {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "obj_probe.wasm");
            None
        }
    }
}

async fn deploy_probe(st: &Arc<AppState>, wasm: &[u8], t: &str) {
    let q = format!("verb={t}/{{id}}:run&kind=action&exec=public&wall_ms=30000&object=allow");
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/act/modules?{q}"))
        .header(axum::http::header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(axum::http::header::CONTENT_TYPE, "application/wasm")
        .body(axum::body::Body::from(wasm.to_vec()))
        .unwrap();
    use tower::ServiceExt;
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "deploy obj-probe: {}", String::from_utf8_lossy(&body));
}

async fn run_probe(st: &Arc<AppState>, route_obj: &str, script: &str) -> R {
    raw(st, "POST", &format!("/act/{route_obj}:run"), Some(&token("alice")), Some("text/plain"), script).await
}

/// A `:verb` route whose object part is over the cap is refused before the verb runs; at the cap it runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_route_over_the_cap_is_refused_and_the_verb_does_not_run() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let t = tag();
        deploy_probe(&st, &wasm, &t).await;
        // The route is `<t>/{id}`: one long id segment, so the object path is `<t>/<id>`.
        let id = |total: usize| "z".repeat(total - t.len() - 1);
        let ok = format!("{t}/{}", id(CAP));
        let r = run_probe(&st, &ok, "set k v").await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] control: the verb runs at the cap: {}", r.text);
        let over = format!("{t}/{}", id(CAP + 1));
        let r = run_probe(&st, &over, "set k v").await;
        assert_cap_refusal(n, "POST at 1025 bytes", &r);
        assert!(!exists(&st, &over), "[{n}] the verb did not run: nothing is bound or stored");
    }
}

// ---- the verb tier ------------------------------------------------------------------------------

/// `set-at`, `set-at-j`, `set-bytes-at` over the cap answer `invalid-input` and store nothing;
/// `get-at` sees nothing even where a row exists; at the cap each works.
#[tokio::test(flavor = "multi_thread")]
async fn the_verb_tier_refuses_a_path_over_the_cap() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let t = tag();
        deploy_probe(&st, &wasm, &t).await;
        let home = format!("{t}/home");
        let r =
            raw(&st, "PUT", &format!("/act/{home}"), Some(&token("alice")), Some("application/json"), r#"{"k":"1"}"#)
                .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] seed home: {}", r.text);

        let over = path_of(&format!("{t}o"), CAP + 1);
        let at = path_of(&format!("{t}c"), CAP);
        let mut seeded = std::collections::BTreeMap::new();
        seeded.insert("k".to_string(), serde_json::Value::from("secretval"));
        seeded.insert("$owner".to_string(), serde_json::Value::from("alice"));
        st.store.put_attrs(&over, &seeded).expect("seed");

        let script = format!(
            "multi\nsetat {over} k v\nsetatj {over} k {}\nsetbytesat {over} text/plain x\ngetat {over} k\nsetat {at} k v\ngetat {at} k\nsetbytesat {at} text/plain x",
            json!("v")
        );
        let r = run_probe(&st, &home, &script).await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] the invocation itself runs: {}", r.text);
        let lines: Vec<&str> = r.text.lines().collect();
        assert_eq!(lines.len(), 7, "[{n}] one line per command: {}", r.text);
        for (i, what) in [(0, "set-at"), (1, "set-at json"), (2, "set-bytes-at")] {
            assert!(lines[i].starts_with("ERR:invalid-input:"), "[{n}] {what} over the cap: {}", lines[i]);
            assert!(lines[i].contains("1024"), "[{n}] {what}: the message names the cap: {}", lines[i]);
        }
        assert_eq!(lines[3], "<none>", "[{n}] get-at over the cap reads through nothing: {}", lines[3]);
        assert_eq!(lines[4], "ok", "[{n}] control set-at at the cap");
        assert_eq!(lines[5], "v", "[{n}] control get-at at the cap");
        assert_eq!(lines[6], "ok", "[{n}] control set-bytes-at at the cap");
        let kept = st.store.get_attrs(&over).expect("attrs");
        assert_eq!(kept.get("k").and_then(|v| v.as_str()), Some("secretval"), "[{n}] the over-cap row is untouched");
        assert!(!kept.contains_key("$blob"), "[{n}] no blob was bound over the cap");
    }
}
