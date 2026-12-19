//! ADR-0187: the invocation write scope across the isolation worker, an asynchronous operation and an
//! Idempotency-Key replay. The verb under test is `examples/obj-probe-sdk` (`setat <path> <key> <value>`), deployed by
//! bob as a public action that alice invokes, so every write it makes is a stranger's write with alice's authority.
//!
//! Each cell runs in process and under `RESTACT_ISOLATION=process` (the real host binary as the worker), at both
//! consistency levels where the cell is about a write. `scripts/verb-contract-test.sh` drives the same behaviour over a
//! live host. One filter selects the file: `cargo test -p restactd --lib write_scope_wire`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::grants_tests::{token, uniq, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const FIELD: &str = "restact-write-scope";
const PROBE_REL: &str = "../examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm";
const HTTP_PROBE_REL: &str = "../examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm";

struct Out {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Out {
    fn echo(&self) -> Option<String> {
        let all: Vec<&str> = self.headers.get_all(FIELD).iter().filter_map(|v| v.to_str().ok()).collect();
        (!all.is_empty()).then(|| all.join(", "))
    }
    fn forbidden(&self) -> bool {
        self.status == StatusCode::FORBIDDEN && self.text.contains("\"restact_code\":\"forbidden\"")
    }
}

struct World {
    st: Arc<AppState>,
    /// Alice invokes; bob owns the verb and the stranger's objects.
    alice: String,
    bob: String,
    /// The route of bob's deployed `setat` verb, and a prefix unique to the world.
    route: String,
    p: String,
    /// The patching worker's out directory, when the world has one.
    patch: Option<std::path::PathBuf>,
    _dir: Option<tempfile::TempDir>,
}

#[derive(Clone, Copy)]
struct Cfg {
    process: bool,
    atomic: bool,
    patching: bool,
}

impl World {
    async fn build(cfg: Cfg) -> Option<World> {
        let wasm = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PROBE_REL)).ok();
        let Some(wasm) = wasm else {
            crate::tests::require_artifact::missing(
                crate::tests::require_artifact::Artifact::Demo,
                "obj_probe_sdk.wasm",
            );
            return None;
        };
        let (store, dir): (Arc<dyn Store>, Option<tempfile::TempDir>) = if cfg.process {
            let d = tempfile::tempdir().expect("tempdir");
            (Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(d.path())).expect("FsStore")), Some(d))
        } else {
            (Arc::new(crate::store::MemStore::new()), None)
        };
        let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        inner.set_atomic_invocation(cfg.atomic);
        let mut patch = None;
        let st = if cfg.process {
            let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
                if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                    panic!("RESTACT_REQUIRE_JS=1 but the restactd binary could not be built");
                }
                return None;
            };
            let d = dir.as_ref().expect("dir").path();
            let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(d.to_str().expect("utf8").to_string()))
                .expect("process executor");
            pe.with_test_compile_child();
            if cfg.patching {
                let (exe, out) = crate::tests::worker_no_cache_key_tests::patching_worker(d, &host);
                patch = Some(out);
                pe.set_exe(exe);
            } else {
                pe.set_exe(host);
            }
            pe.set_confinement(None);
            crate::tests::http_tests::mk_state(Arc::new(pe), Some(SECRET.to_vec()), Default::default())
        } else {
            crate::tests::http_tests::mk_state(Arc::new(inner), Some(SECRET.to_vec()), Default::default())
        };
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&[], &[], false));
        let tag: String = uniq("w").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let st = Arc::new(st);
        // The deploy gate grants `request`/`response` only to a host that advertises `verb-http-handler`.
        crate::discovery::refresh_advertised_features(&st);
        let w = World {
            st,
            alice: token(&uniq("alice")),
            bob: token(&uniq("bob")),
            route: format!("{tag}-x:act"),
            p: tag,
            patch,
            _dir: dir,
        };
        let q = format!("modules?verb={}&kind=action&exec=public&object=allow&wall_ms=30000", w.route);
        let r = w.send("POST", &format!("/act/{q}"), Some(&w.bob), &[("content-type", "application/wasm")], wasm).await;
        assert_eq!(
            r.status,
            StatusCode::CREATED,
            "deploy obj-probe-sdk: rebuild it with scripts/build-examples.sh ({})",
            r.text
        );
        Some(w)
    }

    async fn send(&self, method: &str, uri: &str, tok: Option<&str>, headers: &[(&str, &str)], body: Vec<u8>) -> Out {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(t) = tok {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body)).expect("request"))
            .await
            .expect("response");
        let (parts, body) = resp.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.expect("body");
        Out { status: parts.status, headers: parts.headers, text: String::from_utf8_lossy(&bytes).to_string() }
    }

    /// Bob's `http-probe` deployed as a public HTTP action; its route. The probe runs the JSON ops it is sent.
    async fn deploy_http(&self) -> Option<String> {
        let wasm = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(HTTP_PROBE_REL)).ok();
        let Some(wasm) = wasm else {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "http_probe.wasm");
            return None;
        };
        let route = format!("{}-h:act", self.p);
        let q = format!("modules?verb={route}&kind=action&exec=public&http=true&object=allow&wall_ms=30000");
        let r = self
            .send("POST", &format!("/act/{q}"), Some(&self.bob), &[("content-type", "application/wasm")], wasm)
            .await;
        assert_eq!(
            r.status,
            StatusCode::CREATED,
            "deploy http-probe: rebuild it with scripts/build-examples.sh ({})",
            r.text
        );
        Some(route)
    }

    /// Alice sets the property `value` of her object `hv` through bob's HTTP verb.
    async fn http_call(&self, route: &str, v: &str, extra: &[(&str, &str)]) -> Out {
        let ops = json!([{"op":"set-at","path":self.path("hv"),"value":v},{"op":"body","value":"ran"}])
            .to_string()
            .into_bytes();
        let mut h = vec![("content-type", "application/json")];
        h.extend_from_slice(extra);
        self.send("POST", &format!("/act/{route}"), Some(&self.alice), &h, ops).await
    }

    fn path(&self, rest: &str) -> String {
        format!("{}/{rest}", self.p)
    }

    /// An object `who` owns; `open` lets anyone write it.
    async fn seed(&self, who: &str, rest: &str, open: bool) {
        let body = if open {
            json!({"k":"orig","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}})
        } else {
            json!({"k":"orig"})
        };
        let r = self
            .send(
                "PUT",
                &format!("/act/{}", self.path(rest)),
                Some(who),
                &[("content-type", "application/json")],
                body.to_string().into_bytes(),
            )
            .await;
        assert!(r.status.is_success(), "seed {rest}: {} {}", r.status, r.text);
    }

    /// Alice's `setat <path> <k> <v>`, with `extra` request headers.
    async fn setat(&self, rest: &str, k: &str, v: &str, extra: &[(&str, &str)]) -> Out {
        let mut h = vec![("content-type", "text/plain")];
        h.extend_from_slice(extra);
        self.send(
            "POST",
            &format!("/act/{}", self.route),
            Some(&self.alice),
            &h,
            format!("setat {} {k} {v}", self.path(rest)).into_bytes(),
        )
        .await
    }

    async fn k_of(&self, who: &str, rest: &str) -> String {
        let r = self.send("GET", &format!("/act/{}", self.path(rest)), Some(who), &[], Vec::new()).await;
        serde_json::from_str::<Value>(&r.text)
            .ok()
            .and_then(|v| v["k"].as_str().map(str::to_string))
            .unwrap_or_else(|| format!("<{} {}>", r.status, r.text))
    }

    /// Poll an operation (its `Location`) until done; the final body.
    async fn await_op(&self, loc: &str) -> Value {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let r = self.send("GET", loc, Some(&self.alice), &[], Vec::new()).await;
            let v: Value = serde_json::from_str(&r.text).unwrap_or(Value::Null);
            if v["done"] == true {
                return v;
            }
            assert!(Instant::now() < until, "the operation did not finish: {} {}", r.status, r.text);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

fn q(s: &str) -> String {
    format!("\"{s}\"")
}

const LEGS: [(&str, Cfg); 4] = [
    ("in process", Cfg { process: false, atomic: false, patching: false }),
    ("in process, atomic", Cfg { process: false, atomic: true, patching: false }),
    ("isolation", Cfg { process: true, atomic: false, patching: false }),
    ("isolation, atomic", Cfg { process: true, atomic: true, patching: false }),
];

// ---- the scope reaches the worker -----------------------------------------------------------------

/// A scoped invoke refuses an out-of-scope write whoever's object it names, admits an in-scope one, and `none` admits
/// none, identically in process and in a worker; the control (the same call unscoped) shows the verb would have written.
#[tokio::test(flavor = "multi_thread")]
async fn write_scope_wire_a_scoped_invoke_is_bounded_in_process_and_in_a_worker() {
    for (leg, cfg) in LEGS {
        let Some(w) = World::build(cfg).await else { return };
        w.seed(&w.alice, "a-own", false).await;
        w.seed(&w.alice, "a-own2", false).await;
        w.seed(&w.bob, "b-open", true).await;

        let r = w.setat("b-open", "k", "ctl", &[]).await;
        assert_eq!(r.status, StatusCode::OK, "[{leg}] control: the unscoped write is admitted: {}", r.text);
        assert_eq!(r.echo(), None, "[{leg}] an unscoped request carries no field back");
        assert_eq!(w.k_of(&w.bob, "b-open").await, "ctl", "[{leg}] control: it landed");

        let elsewhere = q("elsewhere/x");
        for (target, scope) in [
            ("b-open", elsewhere.clone()),
            ("a-own", elsewhere.clone()),
            ("a-own2", q(&w.path("a-own"))),
            ("a-new", elsewhere.clone()),
            ("a-own", "none".to_string()),
        ] {
            let r = w.setat(target, "k", "changed", &[("Restact-Write-Scope", &scope)]).await;
            assert!(r.forbidden(), "[{leg}] {target} under {scope}: wanted 403 forbidden, got {} {}", r.status, r.text);
            assert_eq!(r.echo().as_deref(), Some(scope.as_str()), "[{leg}] the refusal echoes the scope");
        }
        assert_eq!(w.k_of(&w.bob, "b-open").await, "ctl", "[{leg}] the open object is unchanged");
        assert_eq!(w.k_of(&w.alice, "a-own").await, "orig", "[{leg}] the caller's own object is unchanged");
        assert_eq!(
            w.k_of(&w.alice, "a-own2").await,
            "orig",
            "[{leg}] the object past the segment boundary is unchanged"
        );
        let r = w.send("GET", &format!("/act/{}", w.path("a-new")), Some(&w.alice), &[], Vec::new()).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{leg}] the refused creation left no object");

        let inside = q(&w.path("a-own"));
        let r = w.setat("a-own", "k", "inside", &[("Restact-Write-Scope", &inside)]).await;
        assert_eq!(r.status, StatusCode::OK, "[{leg}] an in-scope write is admitted: {}", r.text);
        assert_eq!(r.echo().as_deref(), Some(inside.as_str()));
        assert_eq!(w.k_of(&w.alice, "a-own").await, "inside", "[{leg}] and lands");
        let beneath = q(&w.p);
        let r = w.setat("a-own2", "k", "beneath", &[("Restact-Write-Scope", &beneath)]).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "[{leg}] a scope naming an ancestor admits what is beneath it: {}",
            r.text
        );
        assert_eq!(w.k_of(&w.alice, "a-own2").await, "beneath", "[{leg}] and it lands");
    }
}

/// What the parent sends is what the worker enforces: the request frame carries the scope text, and a worker handed a
/// scope the HTTP request never carried enforces that one.
#[tokio::test(flavor = "multi_thread")]
async fn write_scope_wire_the_worker_enforces_the_scope_on_its_request_frame() {
    let Some(w) = World::build(Cfg { process: true, atomic: false, patching: true }).await else { return };
    let out = w.patch.clone().expect("patching worker");
    w.seed(&w.alice, "a-own", false).await;

    let inside = q(&w.path("a-own"));
    let r = w.setat("a-own", "k", "one", &[("Restact-Write-Scope", &inside)]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let sent: Value =
        serde_json::from_slice(&std::fs::read(out.join("request.json")).expect("the proxy recorded the request"))
            .expect("JSON");
    assert_eq!(
        sent["write_scope"].as_str(),
        Some(inside.as_str()),
        "a scoped request's frame carries the scope: {sent}"
    );

    let r = w.setat("a-own", "k", "two", &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let sent: Value = serde_json::from_slice(&std::fs::read(out.join("request.json")).expect("request")).expect("JSON");
    assert!(sent.get("write_scope").is_none(), "an unscoped request's frame names no scope: {sent}");
    assert_eq!(w.k_of(&w.alice, "a-own").await, "two");

    // The HTTP request carries nothing; the frame says `elsewhere/x`, so the worker must refuse.
    std::fs::write(out.join("patch.json"), json!({"write_scope": q("elsewhere/x")}).to_string()).expect("patch");
    let r = w.setat("a-own", "k", "three", &[]).await;
    assert!(r.forbidden(), "the worker enforces a scope its frame names: {} {}", r.status, r.text);
    assert_eq!(w.k_of(&w.alice, "a-own").await, "two", "and the write did not land");
}

/// A worker handed a scope it cannot parse runs nothing and answers `500 internal`; the control proves the harness
/// reaches the verb.
#[tokio::test(flavor = "multi_thread")]
async fn write_scope_wire_a_worker_given_an_unparsable_scope_runs_nothing() {
    let Some(w) = World::build(Cfg { process: true, atomic: false, patching: true }).await else { return };
    let out = w.patch.clone().expect("patching worker");
    w.seed(&w.alice, "a-own", false).await;
    let patch = |v: Value| std::fs::write(out.join("patch.json"), v.to_string()).expect("patch");

    patch(json!({"write_scope": q(&w.path("a-own"))}));
    let r = w.setat("a-own", "k", "control", &[]).await;
    assert_eq!(r.status, StatusCode::OK, "control: a readable scope that admits the write runs it: {}", r.text);
    assert_eq!(w.k_of(&w.alice, "a-own").await, "control");

    for bad in ["garbage", "", "\"a/../b\"", "none, \"a\""] {
        patch(json!({"write_scope": bad}));
        let r = w.setat("a-own", "k", "never", &[]).await;
        assert_eq!(
            (r.status.as_u16(), r.text.contains("\"restact_code\":\"internal\"")),
            (500, true),
            "{bad:?}: a scope the worker cannot read is refused: {} {}",
            r.status,
            r.text
        );
        assert_eq!(w.k_of(&w.alice, "a-own").await, "control", "{bad:?}: the verb did not run");
    }
}

// ---- an asynchronous operation keeps its scope -----------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn write_scope_wire_an_async_operation_keeps_the_scope_it_started_under() {
    for (leg, cfg) in LEGS {
        let Some(w) = World::build(cfg).await else { return };
        w.seed(&w.alice, "a-own", false).await;
        w.seed(&w.bob, "b-open", true).await;
        let prefer = ("Prefer", "respond-async");

        // Out of scope: the 202 echoes, the operation ends forbidden, nothing lands.
        let scope = q("elsewhere/x");
        let r = w.setat("b-open", "k", "async", &[prefer, ("Restact-Write-Scope", &scope)]).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "[{leg}] {}", r.text);
        assert_eq!(r.echo().as_deref(), Some(scope.as_str()), "[{leg}] the 202 echoes the scope");
        let loc = r.headers.get(header::LOCATION).and_then(|v| v.to_str().ok()).expect("Location").to_string();
        let done = w.await_op(&loc).await;
        assert!(done["error"].to_string().contains("forbidden"), "[{leg}] the operation ended refused: {done}");
        assert_eq!(w.k_of(&w.bob, "b-open").await, "orig", "[{leg}] its write never landed");

        // Control: the same operation with no scope writes.
        let r = w.setat("b-open", "k", "async", &[prefer]).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "[{leg}] {}", r.text);
        w.await_op(r.headers.get(header::LOCATION).and_then(|v| v.to_str().ok()).expect("Location")).await;
        assert_eq!(w.k_of(&w.bob, "b-open").await, "async", "[{leg}] control: an unscoped operation lands its write");

        // In scope: the operation writes.
        let inside = q(&w.path("a-own"));
        let r = w.setat("a-own", "k", "inside", &[prefer, ("Restact-Write-Scope", &inside)]).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "[{leg}] {}", r.text);
        w.await_op(r.headers.get(header::LOCATION).and_then(|v| v.to_str().ok()).expect("Location")).await;
        assert_eq!(w.k_of(&w.alice, "a-own").await, "inside", "[{leg}] an operation writes inside its scope");

        // none: nothing.
        let r = w.setat("a-own", "k", "none", &[prefer, ("Restact-Write-Scope", "none")]).await;
        let done = w.await_op(r.headers.get(header::LOCATION).and_then(|v| v.to_str().ok()).expect("Location")).await;
        assert!(done["error"].to_string().contains("forbidden"), "[{leg}] none: {done}");
        assert_eq!(w.k_of(&w.alice, "a-own").await, "inside", "[{leg}] none: nothing landed");
    }
}

// ---- an Idempotency-Key replay carries the original's scope ---------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn write_scope_wire_a_replay_carries_the_scope_the_original_ran_under() {
    for (leg, cfg) in [LEGS[0], LEGS[2]] {
        let Some(w) = World::build(cfg).await else { return };
        w.seed(&w.alice, "idem", false).await;
        let key = |k: &'static str| ("Idempotency-Key", k);
        let s1 = q(&w.path("idem"));

        // A scoped original, replayed with a different scope, with none, and with the same.
        let r = w.setat("idem", "k", "1", &[key("k-scoped"), ("Restact-Write-Scope", &s1)]).await;
        assert_eq!(r.status, StatusCode::OK, "[{leg}] {}", r.text);
        assert_eq!(r.echo().as_deref(), Some(s1.as_str()));
        for (what, extra) in [
            ("a different scope", vec![("Restact-Write-Scope", "\"other/x\"")]),
            ("no scope", vec![]),
            ("none", vec![("Restact-Write-Scope", "none")]),
        ] {
            let mut h = vec![key("k-scoped")];
            h.extend(extra);
            let r = w.setat("idem", "k", "1", &h).await;
            assert_eq!(r.status, StatusCode::OK, "[{leg}] the replay with {what}: {}", r.text);
            assert_eq!(
                r.echo().as_deref(),
                Some(s1.as_str()),
                "[{leg}] the replay with {what} carries the original's scope"
            );
        }

        // An unscoped original, replayed under a scope: no field.
        let r = w.setat("idem", "k", "2", &[key("k-plain")]).await;
        assert_eq!(r.status, StatusCode::OK, "[{leg}] {}", r.text);
        assert_eq!(r.echo(), None);
        let other = q("other/x");
        let r = w.setat("idem", "k", "2", &[key("k-plain"), ("Restact-Write-Scope", &other)]).await;
        assert_eq!(r.status, StatusCode::OK, "[{leg}] {}", r.text);
        assert_eq!(r.echo(), None, "[{leg}] an unscoped original's replay carries no scope, whatever the replay sent");
        assert_eq!(w.k_of(&w.alice, "idem").await, "2", "[{leg}] the replays ran nothing");

        // An asynchronous start: the replayed 202 names the original's scope and the original's operation.
        let prefer = ("Prefer", "respond-async");
        let r = w.setat("idem", "k", "3", &[prefer, key("k-async"), ("Restact-Write-Scope", &s1)]).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "[{leg}] {}", r.text);
        let loc = r.headers.get(header::LOCATION).and_then(|v| v.to_str().ok()).expect("Location").to_string();
        let r2 = w.setat("idem", "k", "3", &[prefer, key("k-async"), ("Restact-Write-Scope", &other)]).await;
        assert_eq!(r2.status, StatusCode::ACCEPTED, "[{leg}] {}", r2.text);
        assert_eq!(
            r2.headers.get(header::LOCATION).and_then(|v| v.to_str().ok()),
            Some(loc.as_str()),
            "[{leg}] the replay is the original's operation"
        );
        assert_eq!(r2.echo().as_deref(), Some(s1.as_str()), "[{leg}] the replayed 202 carries the original's scope");
        w.await_op(&loc).await;
    }
}

/// The HTTP-verb commit sites store the scope too: a keyed, scoped HTTP-verb action's replay, whatever scope it carries,
/// answers the original's; an unscoped original's replay carries none.
#[tokio::test(flavor = "multi_thread")]
async fn write_scope_wire_an_http_verb_replay_carries_the_scope_the_original_ran_under() {
    for (leg, cfg) in [LEGS[0], LEGS[2]] {
        let Some(w) = World::build(cfg).await else { return };
        let Some(route) = w.deploy_http().await else { return };
        w.seed(&w.alice, "hv", false).await;
        // The probe runs these ops as alice: it sets the property `value` of alice's own object.
        let value = || async {
            let r = w.send("GET", &format!("/act/{}", w.path("hv")), Some(&w.alice), &[], Vec::new()).await;
            serde_json::from_str::<Value>(&r.text)
                .ok()
                .and_then(|v| v["value"].as_str().map(str::to_string))
                .unwrap_or_default()
        };
        let s1 = q(&w.path("hv"));

        let r = w.http_call(&route, "1", &[("Idempotency-Key", "h-scoped"), ("Restact-Write-Scope", &s1)]).await;
        assert_eq!(r.status, StatusCode::OK, "[{leg}] {}", r.text);
        assert_eq!(r.echo().as_deref(), Some(s1.as_str()), "[{leg}] control: the original echoes its scope");
        assert_eq!(value().await, "1", "[{leg}] control: the in-scope write landed");
        for (what, extra) in [
            ("a different scope", vec![("Restact-Write-Scope", "\"other/x\"")]),
            ("no scope", vec![]),
            ("none", vec![("Restact-Write-Scope", "none")]),
        ] {
            let mut h = vec![("Idempotency-Key", "h-scoped")];
            h.extend(extra);
            let r = w.http_call(&route, "9", &h).await;
            assert_eq!(r.status, StatusCode::OK, "[{leg}] the replay with {what}: {}", r.text);
            assert!(r.text.contains("ran"), "[{leg}] the replay is the stored response: {}", r.text);
            assert_eq!(
                r.echo().as_deref(),
                Some(s1.as_str()),
                "[{leg}] the HTTP-verb replay with {what} carries the original's scope"
            );
        }
        assert_eq!(value().await, "1", "[{leg}] the replays ran nothing");

        // An unscoped original, replayed under a scope: no field.
        let r = w.http_call(&route, "2", &[("Idempotency-Key", "h-plain")]).await;
        assert_eq!(r.status, StatusCode::OK, "[{leg}] {}", r.text);
        assert_eq!(r.echo(), None);
        let r =
            w.http_call(&route, "9", &[("Idempotency-Key", "h-plain"), ("Restact-Write-Scope", "\"other/x\"")]).await;
        assert_eq!(r.status, StatusCode::OK, "[{leg}] {}", r.text);
        assert_eq!(r.echo(), None, "[{leg}] an unscoped HTTP-verb original's replay carries no scope");
    }
}
