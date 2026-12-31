//! restactd#1099 (ADR-0157): a binary write is an object write. Every committed binary write (the
//! data-plane binary PUT, the embedding API's `object_put_blob_origin`, a verb's `set-bytes` and
//! `set-bytes-at`) publishes the lifecycle event and fires the hook a JSON write does: `onCreate`
//! when nothing was stored before, else `onChange`, with the JSON write's payload (no `$blob-*`
//! member), once per object per commit at either consistency level. A refused write fires nothing,
//! and DELETE of a binary object is an ordinary delete.
//!
//! Tests marked "pins" check delete, refusal and JSON-member behaviour that a binary write must not
//! change.
//!
//! Fixture. The verb under test is `examples/obj-probe` (`scripts/build-examples.sh`), deployed at
//! `{root}/{id}:run` (action) and `:frun` (function). The hooks are JS verbs (the js-runner
//! artifact, `scripts/build-js-runner.sh`) that count their runs per object on a log object outside
//! the hooked pattern. Events are read from the executor's bus. Every test loops [`backends`], and
//! the verb-tier tests run at both consistency levels.
//!
//! Run with `cargo test -p restactd --lib binary_reaction`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::{VerbKind, WasmtimeExecutor};

const PROBE_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";
const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
/// The default `RESTACT_MAX_BLOB_BYTES`; the tests never touch that process-global variable.
const CAP: usize = 8 * 1024 * 1024;

const OPEN: &str = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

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

fn have_runner() -> Option<String> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", p.display());
    }
    eprintln!("  (skip) js-runner unavailable");
    None
}

fn principal(sub: &str) -> Principal {
    Principal {
        subject: Some(sub.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: std::collections::BTreeMap::new(),
        sub_scope: None,
        seeding: Default::default(),
    }
}

struct Resp {
    status: StatusCode,
    body: String,
}

/// What an observer sees of one object: the lifecycle events on its topic and the hook runs.
#[derive(Debug, Clone, PartialEq)]
struct Mark {
    events: usize,
    create: u64,
    change: u64,
    delete: u64,
}

/// What happened to an object since a [`Mark`].
struct Delta {
    events: Vec<(String, Value)>,
    create_hooks: u64,
    change_hooks: u64,
    delete_hooks: u64,
}

impl Delta {
    fn names(&self) -> Vec<&str> {
        self.events.iter().map(|(n, _)| n.as_str()).collect()
    }
    fn hooks(&self) -> (u64, u64, u64) {
        (self.create_hooks, self.change_hooks, self.delete_hooks)
    }
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    root: String,
    alice: String,
    bob: String,
}

impl Fx {
    async fn new(store: Arc<dyn Store>, probe: &[u8], runner: &str, atomic: bool) -> Fx {
        Fx::new_with(store, probe, runner, atomic, |_| {}).await
    }

    /// [`Fx::new`] with alice replaced by an owner no other test shares, for tests that assert
    /// the owner's tally on the durable PostgreSQL database. Returns the fixture and the subject.
    async fn new_owned(store: Arc<dyn Store>, probe: &[u8], runner: &str) -> (Fx, String) {
        let mut fx = Fx::new(store, probe, runner, false).await;
        let who = format!("alice{}", fx.root);
        fx.alice = token(&who);
        (fx, who)
    }

    /// The stored length of a binary object, or `None` when it does not exist.
    fn get_bytes_len(&self, path: &str) -> Option<usize> {
        let attrs = self.st.store.get_attrs(path).expect("get_attrs");
        if attrs.is_empty() {
            return None;
        }
        attrs
            .get("$blob-size")
            .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
            .map(|n| n as usize)
    }

    /// [`Fx::new`] with a hook to configure the executor before it is shared.
    async fn new_with(
        store: Arc<dyn Store>,
        probe: &[u8],
        runner: &str,
        atomic: bool,
        cfg: impl FnOnce(&mut WasmtimeExecutor),
    ) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_atomic_invocation(atomic);
        cfg(&mut exec);
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        let st = Arc::new(st);
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        let tag: String = uniq("br").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let fx = Fx { st, exec, root: format!("br{tag}"), alice: token("alice"), bob: token("bob") };
        for (verb, kind) in [("run", "action"), ("frun", "function")] {
            let q = format!("verb={}/{{id}}:{verb}&kind={kind}&exec=public&wall_ms=30000&object=allow", fx.root);
            let r = fx
                .call("POST", &format!("modules?{q}"), Some(&fx.alice), Some("application/wasm"), probe.to_vec(), &[])
                .await;
            assert_eq!(
                r.status,
                StatusCode::CREATED,
                "deploy obj-probe as {verb}: rebuild it with scripts/build-examples.sh ({})",
                r.body
            );
        }
        // Public read handed down, so bob's hooks may read objects stored without a rule of their own.
        let folder =
            r#"{"k":"v","$policy":{"read":["public"],"write":["owner"],"delete":["owner"],"inherit":["read"]}}"#;
        fx.must_put_json(&fx.alice, &fx.root, folder).await;
        fx.hooks().await;
        fx
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    /// The log object sits outside the hooked `{root}/{id}` pattern, so a hook's own write does not
    /// fire a hook.
    fn log(&self) -> String {
        format!("{}log/runs", self.root)
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        who: Option<&str>,
        ctype: Option<&str>,
        body: Vec<u8>,
        extra: &[(&str, &str)],
    ) -> Resp {
        let mut b = Request::builder().method(method).uri(format!("/act/{path}"));
        if let Some(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(c) = ctype {
            b = b.header(header::CONTENT_TYPE, c);
        }
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body)).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, body: String::from_utf8_lossy(&bytes).to_string() }
    }

    async fn put_json(&self, who: &str, path: &str, body: &str) -> Resp {
        self.call("PUT", path, Some(who), Some("application/json"), body.as_bytes().to_vec(), &[]).await
    }

    async fn put_bin(&self, who: &str, path: &str, ct: &str, bytes: &[u8]) -> Resp {
        self.call("PUT", path, Some(who), Some(ct), bytes.to_vec(), &[]).await
    }

    async fn must_put_json(&self, who: &str, path: &str, body: &str) {
        let r = self.put_json(who, path, body).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            r.body
        );
    }

    async fn must_put_bin(&self, who: &str, path: &str, bytes: &[u8]) {
        let r = self.put_bin(who, path, "image/png", bytes).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup binary PUT {path}: {} {}",
            r.status,
            r.body
        );
    }

    /// An object alice owns, JSON members and this policy.
    async fn seed(&self, path: &str, policy: &str) {
        let body = format!(r#"{{"a":"1","$policy":{policy}}}"#);
        self.must_put_json(&self.alice, path, &body).await;
    }

    /// `onCreate`, `onChange` and `onDelete` hooks (bob's), each counting its runs per object on the
    /// log object.
    async fn hooks(&self) {
        let log = self.log();
        self.must_put_json(
            &self.alice,
            &log,
            r#"{"x":"1","$policy":{"read":["public"],"write":["public"],"delete":["owner"]}}"#,
        )
        .await;
        for (hook, prefix) in [("onCreate", "c_"), ("onChange", "h_"), ("onDelete", "d_")] {
            let src = format!(
                r#"function invoke(i){{ var e={{}}; try{{e=JSON.parse(i);}}catch(x){{}} var k="{prefix}"+String(e.object||"direct").replace(/[^A-Za-z0-9]/g,"_"); var n=Number(obj.getAt("{log}",k)||"0")+1; obj.setAt("{log}",k,String(n)); return "ran"; }}"#
            );
            let q = format!(
                "verb={}/{{id}}:{hook}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
                self.root
            );
            let r = self
                .call("POST", &format!("modules?{q}"), Some(&self.bob), Some("text/javascript"), src.into_bytes(), &[])
                .await;
            assert_eq!(r.status, StatusCode::CREATED, "deploy {hook}: {}", r.body);
        }
    }

    fn events(&self, path: &str) -> Vec<(String, Value)> {
        let (replay, _rx) = self.exec.event_bus().subscribe(path, 0);
        replay.iter().map(|e| (e.name.clone(), serde_json::from_str(&e.data).unwrap_or(Value::Null))).collect()
    }

    async fn runs(&self, path: &str) -> (u64, u64, u64) {
        let r = self.call("GET", &self.log(), Some(&self.alice), None, Vec::new(), &[]).await;
        let log: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
        let key = path.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        let n = |p: &str| log[format!("{p}{key}")].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        (n("c_"), n("h_"), n("d_"))
    }

    async fn mark(&self, path: &str) -> Mark {
        let (create, change, delete) = self.runs(path).await;
        Mark { events: self.events(path).len(), create, change, delete }
    }

    async fn since(&self, path: &str, m: &Mark) -> Delta {
        let (c, h, d) = self.runs(path).await;
        Delta {
            events: self.events(path).split_off(m.events),
            create_hooks: c - m.create,
            change_hooks: h - m.change,
            delete_hooks: d - m.delete,
        }
    }

    fn try_run(
        &self,
        who: &str,
        verb: &str,
        path: &str,
        ops: &str,
    ) -> Result<Vec<String>, crate::wasm_exec::InvokeError> {
        let kind = if verb == "frun" { VerbKind::Function } else { VerbKind::Action };
        let out = self.exec.invoke(
            &format!("{path}:{verb}"),
            Some(kind),
            &principal(who),
            format!("multi\n{ops}").into_bytes(),
        )?;
        Ok(String::from_utf8_lossy(&out).lines().map(String::from).collect())
    }

    fn run(&self, who: &str, verb: &str, path: &str, ops: &str) -> Vec<String> {
        self.try_run(who, verb, path, ops).unwrap_or_else(|e| panic!("invoke {path}:{verb} failed: {e:?}\nops:\n{ops}"))
    }
}

/// The event payload is the JSON write's: `{event, object, subject}` plus the host's `$publisher`,
/// and never a member that describes the value.
fn assert_plain_payload(n: &str, label: &str, p: &Value, name: &str, object: &str, subject: &str) {
    assert_eq!(p["event"], name, "[{n}] {label}: {p}");
    assert_eq!(p["object"], object, "[{n}] {label}: {p}");
    assert_eq!(p["subject"], subject, "[{n}] {label}: {p}");
    assert!(p["$publisher"].is_object(), "[{n}] {label}: the host stamps $publisher: {p}");
    for k in p.as_object().expect("payload object").keys() {
        assert!(
            matches!(k.as_str(), "event" | "object" | "subject" | "actor" | "$publisher"),
            "[{n}] {label}: payload member {k} is not part of the lifecycle payload: {p}"
        );
    }
}

const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff];
const PNG2: &[u8] = &[0xde, 0xad, 0x00, 0xbe, 0xef, 0xff];

// ---------------------------------------------------------------------------------------------
// The data plane
// ---------------------------------------------------------------------------------------------

/// A binary PUT on an absent object publishes one `onCreate`; each later PUT, identical bytes or
/// not, publishes one `onChange`. The payload has the shape a JSON write's has.
async fn br1_data_plane_binary_put_publishes_create_then_change() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), &probe, &runner, false).await;
        // The JSON write, as the control for the payload's shape.
        let j = fx.p("json");
        let jm = fx.mark(&j).await;
        fx.must_put_json(&fx.alice, &j, r#"{"a":"1"}"#).await;
        let jd = fx.since(&j, &jm).await;
        assert_eq!(jd.names(), ["onCreate"], "[{n}] control: a JSON create publishes onCreate");
        assert_plain_payload(n, "json control", &jd.events[0].1, "onCreate", &j, "alice");
        let json_keys: Vec<&String> = jd.events[0].1.as_object().unwrap().keys().collect();

        let o = fx.p("bin");
        let m = fx.mark(&o).await;
        let r = fx.put_bin(&fx.alice, &o, "image/png", PNG).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.body);
        let d = fx.since(&o, &m).await;
        assert_eq!(d.names(), ["onCreate"], "[{n}] a binary create publishes one onCreate");
        assert_plain_payload(n, "create", &d.events[0].1, "onCreate", &o, "alice");
        let bin_keys: Vec<&String> = d.events[0].1.as_object().unwrap().keys().collect();
        assert_eq!(bin_keys, json_keys, "[{n}] the binary event has the JSON event's members");

        for (label, bytes) in [("identical bytes", PNG), ("different bytes", PNG2)] {
            let m = fx.mark(&o).await;
            let r = fx.put_bin(&fx.alice, &o, "image/png", bytes).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {label}: {}", r.body);
            let d = fx.since(&o, &m).await;
            assert_eq!(d.names(), ["onChange"], "[{n}] {label}: an overwrite publishes one onChange");
            assert_plain_payload(n, label, &d.events[0].1, "onChange", &o, "alice");
        }
    }
}

/// The hooks fire with the events: `onCreate` once on the create, `onChange` once per overwrite.
async fn br2_data_plane_binary_put_fires_the_hooks() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), &probe, &runner, false).await;
        let o = fx.p("hook");
        let m = fx.mark(&o).await;
        fx.must_put_bin(&fx.alice, &o, PNG).await;
        assert_eq!(fx.since(&o, &m).await.hooks(), (1, 0, 0), "[{n}] a binary create fires onCreate once");
        let m = fx.mark(&o).await;
        fx.must_put_bin(&fx.alice, &o, PNG).await;
        assert_eq!(fx.since(&o, &m).await.hooks(), (0, 1, 0), "[{n}] an identical overwrite still fires onChange once");
        let m = fx.mark(&o).await;
        fx.must_put_bin(&fx.alice, &o, PNG2).await;
        assert_eq!(fx.since(&o, &m).await.hooks(), (0, 1, 0), "[{n}] a different overwrite fires onChange once");
    }
}

/// The registrant read gate is unchanged (ADR-0120 D8): bob's hook does not run for an object bob
/// cannot read, whatever kind of write it was. The event is still published, and the open object
/// is the control that the hook runs at all.
async fn br3_binary_put_respects_the_registrant_read_gate() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), &probe, &runner, false).await;
        let (open, closed) = (fx.p("open"), fx.p("closed"));
        fx.seed(&open, OPEN).await;
        fx.seed(&closed, OWNER_ONLY).await;
        let (mo, mc) = (fx.mark(&open).await, fx.mark(&closed).await);
        fx.must_put_bin(&fx.alice, &open, PNG).await;
        fx.must_put_bin(&fx.alice, &closed, PNG).await;
        let (d_open, d_closed) = (fx.since(&open, &mo).await, fx.since(&closed, &mc).await);
        assert_eq!(d_open.hooks(), (0, 1, 0), "[{n}] control: the open object's binary write fires bob's hook");
        assert_eq!(d_closed.hooks(), (0, 0, 0), "[{n}] bob cannot read the closed object: no hook run");
        assert_eq!(
            d_closed.names(),
            ["onChange"],
            "[{n}] the event is published regardless: delivery is read-gated per subscriber"
        );
    }
}

/// The embedding API's `object_put_blob_origin` is a binary write like the HTTP one.
async fn br4_embedding_api_blob_put_publishes_and_fires() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), &probe, &runner, false).await;
        let o = fx.p("embed");
        let m = fx.mark(&o).await;
        let created = fx
            .exec
            .object_put_blob_origin(
                &o,
                &principal("alice"),
                "image/png",
                PNG.to_vec(),
                None,
                crate::ancestry_guard::CreateOrigin::REQUEST,
            )
            .expect("create");
        assert!(created, "[{n}] the first write created the object");
        let d = fx.since(&o, &m).await;
        assert_eq!(d.names(), ["onCreate"], "[{n}]");
        assert_eq!(d.hooks(), (1, 0, 0), "[{n}]");
        let m = fx.mark(&o).await;
        let created = fx
            .exec
            .object_put_blob_origin(
                &o,
                &principal("alice"),
                "image/png",
                PNG2.to_vec(),
                None,
                crate::ancestry_guard::CreateOrigin::REQUEST,
            )
            .expect("overwrite");
        assert!(!created, "[{n}] the second write did not create");
        let d = fx.since(&o, &m).await;
        assert_eq!(d.names(), ["onChange"], "[{n}]");
        assert_eq!(d.hooks(), (0, 1, 0), "[{n}]");
    }
}

/// A JSON PUT onto a binary object and a binary PUT onto a JSON object each fire `onChange` (the
/// object exists either way).
async fn br5_switching_between_json_and_binary_is_a_change() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), &probe, &runner, false).await;
        let (jb, bj) = (fx.p("json-then-bin"), fx.p("bin-then-json"));
        fx.must_put_json(&fx.alice, &jb, r#"{"a":"1"}"#).await;
        let m = fx.mark(&jb).await;
        fx.must_put_bin(&fx.alice, &jb, PNG).await;
        let d = fx.since(&jb, &m).await;
        assert_eq!(d.names(), ["onChange"], "[{n}] a binary PUT onto a JSON object is a change");
        assert_eq!(d.hooks(), (0, 1, 0), "[{n}]");

        fx.must_put_bin(&fx.alice, &bj, PNG).await;
        let m = fx.mark(&bj).await;
        fx.must_put_json(&fx.alice, &bj, r#"{"a":"1"}"#).await;
        let d = fx.since(&bj, &m).await;
        assert_eq!(d.names(), ["onChange"], "[{n}] pins: a JSON PUT onto a binary object is a change");
        assert_eq!(d.hooks(), (0, 1, 0), "[{n}]");
    }
}

/// DELETE of a binary object is an ordinary delete: one `onDelete`, one hook run. Pins.
async fn br6_delete_of_a_binary_object_is_an_ordinary_delete() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), &probe, &runner, false).await;
        let o = fx.p("del");
        fx.must_put_bin(&fx.alice, &o, PNG).await;
        let m = fx.mark(&o).await;
        let r = fx.call("DELETE", &o, Some(&fx.alice), None, Vec::new(), &[]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        let d = fx.since(&o, &m).await;
        assert_eq!(d.names(), ["onDelete"], "[{n}] pins: one onDelete");
        assert_eq!(d.hooks(), (0, 0, 1), "[{n}] pins: the onDelete hook ran once");
        // Re-creating the path with bytes begins a new incarnation: an onCreate after the onDelete.
        let m = fx.mark(&o).await;
        fx.must_put_bin(&fx.alice, &o, PNG2).await;
        let d = fx.since(&o, &m).await;
        assert_eq!(d.names(), ["onCreate"], "[{n}] a binary re-creation publishes the incarnation boundary's onCreate");
    }
}

/// A write refused before it commits fires nothing: 415, 413, 403, a failed `If-Match`, and a `null`
/// `$blob` member (reserved names cannot be removed, ADR-0127). Every refusal also stores nothing.
async fn br7_refused_data_plane_binary_writes_fire_nothing() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), &probe, &runner, false).await;
        let o = fx.p("refused");
        fx.seed(&o, OWNER_ONLY).await;
        // The control: the same object takes a binary write from its owner and publishes it, so an
        // empty delta below cannot mean the harness never saw an event.
        let m = fx.mark(&o).await;
        fx.must_put_bin(&fx.alice, &o, PNG).await;
        assert_eq!(
            fx.since(&o, &m).await.names(),
            ["onChange"],
            "[{n}] control: the owner's binary write is published"
        );

        let before = fx.st.store.get_attrs(&o).unwrap();
        let m = fx.mark(&o).await;
        let tag = fx.call("GET", &o, Some(&fx.alice), None, Vec::new(), &[]).await;
        assert_eq!(tag.status, StatusCode::OK, "[{n}]");
        let big = vec![0xABu8; CAP + 1];
        let cases: Vec<(&str, Resp)> = vec![
            ("no Content-Type", fx.call("PUT", &o, Some(&fx.alice), None, PNG.to_vec(), &[]).await),
            ("over the cap", fx.put_bin(&fx.alice, &o, "image/png", &big).await),
            ("not permitted to write", fx.put_bin(&fx.bob, &o, "image/png", PNG2).await),
            (
                "a failed If-Match",
                fx.call(
                    "PUT",
                    &o,
                    Some(&fx.alice),
                    Some("image/png"),
                    PNG2.to_vec(),
                    &[("if-match", "\"not-the-tag\"")],
                )
                .await,
            ),
            ("a null $blob member", fx.put_json(&fx.alice, &o, r#"{"$blob":null}"#).await),
            ("a null $blob-type member", fx.put_json(&fx.alice, &o, r#"{"$blob-type":null}"#).await),
        ];
        for (label, r) in &cases {
            assert!(r.status.is_client_error(), "[{n}] {label}: wanted a refusal, got {} {}", r.status, r.body);
        }
        let d = fx.since(&o, &m).await;
        assert!(d.events.is_empty(), "[{n}] a refused write publishes nothing: {:?}", d.names());
        assert_eq!(d.hooks(), (0, 0, 0), "[{n}] a refused write fires no hook");
        assert_eq!(fx.st.store.get_attrs(&o).unwrap(), before, "[{n}] a refused write stores nothing");
    }
}

// ---------------------------------------------------------------------------------------------
// A verb's set-bytes and set-bytes-at
// ---------------------------------------------------------------------------------------------

/// A bytes-only commit on the bound object publishes and fires, at both consistency levels.
async fn br8_verb_set_bytes_on_the_bound_object_publishes_and_fires() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{}{}", b.name, if atomic { "/atomic" } else { "" });
            let fx = Fx::new(b.store.clone(), &probe, &runner, atomic).await;
            // An existing object: onChange.
            let o = fx.p("bound");
            fx.seed(&o, OPEN).await;
            let m = fx.mark(&o).await;
            assert_eq!(fx.run("bob", "run", &o, "setbytes image/png hello"), ["ok"], "[{n}]");
            let d = fx.since(&o, &m).await;
            assert_eq!(d.names(), ["onChange"], "[{n}] a bytes-only commit publishes one onChange");
            assert_plain_payload(&n, "verb", &d.events[0].1, "onChange", &o, "bob");
            assert_eq!(d.hooks(), (0, 1, 0), "[{n}]");
            // An absent object: onCreate, since nothing was stored before the commit.
            let a = fx.p("bound-absent");
            let m = fx.mark(&a).await;
            assert_eq!(fx.run("bob", "run", &a, "setbytes image/png hello"), ["ok"], "[{n}]");
            let d = fx.since(&a, &m).await;
            assert_eq!(d.names(), ["onCreate"], "[{n}] a bytes-only creation publishes onCreate");
            assert_eq!(d.hooks(), (1, 0, 0), "[{n}]");
        }
    }
}

/// One reaction per object per commit: `set` and `set-bytes` on the bound object in one frame fire
/// once, and a second `set-bytes` in the same frame adds none: the bytes do not add a reaction
/// beside the JSON member's.
async fn br9_a_frame_with_set_and_set_bytes_reacts_once() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{}{}", b.name, if atomic { "/atomic" } else { "" });
            let fx = Fx::new(b.store.clone(), &probe, &runner, atomic).await;
            let o = fx.p("mixed");
            fx.seed(&o, OPEN).await;
            let m = fx.mark(&o).await;
            let ops = "set k v\nsetbytes image/png one\nsetbytes image/png two";
            assert_eq!(fx.run("bob", "run", &o, ops), ["ok", "ok", "ok"], "[{n}]");
            let d = fx.since(&o, &m).await;
            assert_eq!(d.names(), ["onChange"], "[{n}] one event for the frame's whole write set");
            assert_eq!(d.hooks(), (0, 1, 0), "[{n}] one hook run");
            // On an absent object the single reaction is the create.
            let a = fx.p("mixed-absent");
            let m = fx.mark(&a).await;
            assert_eq!(fx.run("bob", "run", &a, "set k v\nsetbytes image/png one"), ["ok", "ok"], "[{n}]");
            let d = fx.since(&a, &m).await;
            assert_eq!(d.names(), ["onCreate"], "[{n}] created iff nothing was stored before the commit");
            assert_eq!(d.hooks(), (1, 0, 0), "[{n}]");
        }
    }
}

/// `set-bytes-at` on another object. `conditional`: committed and published at each call, as
/// `set-at` is. `atomic-invocation`: buffered, and the object reacts once after the commit.
async fn br10_verb_set_bytes_at_reacts_per_consistency_level() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{}{}", b.name, if atomic { "/atomic" } else { "" });
            let fx = Fx::new(b.store.clone(), &probe, &runner, atomic).await;
            let (home, other) = (fx.p("home"), fx.p("other"));
            fx.seed(&home, OPEN).await;
            fx.seed(&other, OPEN).await;
            let (mh, mo) = (fx.mark(&home).await, fx.mark(&other).await);
            let ops = format!("setbytesat {other} image/png one\nsetbytesat {other} image/png two");
            assert_eq!(fx.run("bob", "run", &home, &ops), ["ok", "ok"], "[{n}]");
            let d = fx.since(&other, &mo).await;
            if atomic {
                assert_eq!(d.names(), ["onChange"], "[{n}] atomic: one reaction for the commit");
                assert_eq!(d.hooks(), (0, 1, 0), "[{n}]");
            } else {
                assert_eq!(d.names(), ["onChange", "onChange"], "[{n}] conditional: one reaction per call, as set-at");
                assert_eq!(d.hooks(), (0, 2, 0), "[{n}]");
            }
            assert_plain_payload(&n, "set-bytes-at", &d.events[0].1, "onChange", &other, "bob");
            assert!(fx.since(&home, &mh).await.events.is_empty(), "[{n}] the bound object was not written");
        }
    }
}

/// `set-bytes-at` on an absent object creates it: `onCreate`, once, at either consistency level.
async fn br10b_verb_set_bytes_at_creating_an_object_publishes_on_create() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{}{}", b.name, if atomic { "/atomic" } else { "" });
            let fx = Fx::new(b.store.clone(), &probe, &runner, atomic).await;
            let home = fx.p("home-c");
            fx.seed(&home, OPEN).await;
            let fresh = fx.p("other-absent");
            let m = fx.mark(&fresh).await;
            assert_eq!(fx.run("bob", "run", &home, &format!("setbytesat {fresh} image/png one")), ["ok"], "[{n}]");
            let d = fx.since(&fresh, &m).await;
            assert_eq!(d.names(), ["onCreate"], "[{n}] a bytes-only creation of another object publishes onCreate");
            assert_eq!(d.hooks(), (1, 0, 0), "[{n}]");
        }
    }
}

/// `atomic-invocation`: bytes to the bound object, and bytes plus JSON to a foreign one, react
/// exactly once per changed object after the commit; a trapping frame reacts for none.
async fn br11_atomic_frame_reacts_once_per_changed_object_and_a_trap_for_none() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), &probe, &runner, true).await;
        let (home, other) = (fx.p("a-home"), fx.p("a-other"));
        fx.seed(&home, OPEN).await;
        fx.seed(&other, OPEN).await;
        let (mh, mo) = (fx.mark(&home).await, fx.mark(&other).await);
        let ops =
            format!("setbytes image/png b1\nsetbytesat {other} image/png b2\nsetat {other} k v\nsetbytes image/png b3");
        assert_eq!(fx.run("bob", "run", &home, &ops), ["ok", "ok", "ok", "ok"], "[{n}]");
        let (dh, d_o) = (fx.since(&home, &mh).await, fx.since(&other, &mo).await);
        assert_eq!(dh.names(), ["onChange"], "[{n}] the bound object reacts once");
        assert_eq!(d_o.names(), ["onChange"], "[{n}] the foreign object reacts once");
        assert_eq!((dh.hooks(), d_o.hooks()), ((0, 1, 0), (0, 1, 0)), "[{n}]");

        // A trap discards the write set: no event, no hook, nothing stored.
        let (mh, mo) = (fx.mark(&home).await, fx.mark(&other).await);
        let before = (fx.st.store.get_attrs(&home).unwrap(), fx.st.store.get_attrs(&other).unwrap());
        let ops = format!("setbytes image/png t1\nsetbytesat {other} image/png t2\ntrap");
        assert!(fx.try_run("bob", "run", &home, &ops).is_err(), "[{n}] the frame traps");
        assert!(
            fx.since(&home, &mh).await.events.is_empty(),
            "[{n}] a trapped frame publishes nothing for the bound object"
        );
        assert!(
            fx.since(&other, &mo).await.events.is_empty(),
            "[{n}] a trapped frame publishes nothing for the foreign object"
        );
        assert_eq!(fx.since(&home, &mh).await.hooks(), (0, 0, 0), "[{n}]");
        assert_eq!(fx.since(&other, &mo).await.hooks(), (0, 0, 0), "[{n}]");
        assert_eq!(
            (fx.st.store.get_attrs(&home).unwrap(), fx.st.store.get_attrs(&other).unwrap()),
            before,
            "[{n}] nothing was stored"
        );
    }
}

/// A `conditional` frame that traps after a bound `set-bytes` discards it, and so publishes nothing.
async fn br12_a_trapped_conditional_frame_publishes_nothing_for_the_bound_object() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), &probe, &runner, false).await;
        let o = fx.p("trap");
        fx.seed(&o, OPEN).await;
        // The control: the same frame without the trap publishes.
        let m = fx.mark(&o).await;
        assert_eq!(fx.run("bob", "run", &o, "setbytes image/png c"), ["ok"], "[{n}]");
        assert_eq!(fx.since(&o, &m).await.names(), ["onChange"], "[{n}] control");
        let m = fx.mark(&o).await;
        assert!(fx.try_run("bob", "run", &o, "setbytes image/png t\ntrap").is_err(), "[{n}] the frame traps");
        let d = fx.since(&o, &m).await;
        assert!(d.events.is_empty(), "[{n}] {:?}", d.names());
        assert_eq!(d.hooks(), (0, 0, 0), "[{n}]");
    }
}

/// Verb writes the host refuses fire nothing: a function's `set-bytes` and `set-bytes-at`
/// (`forbidden-side-effect`), a JSON content type, and a value over the cap.
async fn br13_refused_verb_binary_writes_fire_nothing() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{}{}", b.name, if atomic { "/atomic" } else { "" });
            let fx = Fx::new(b.store.clone(), &probe, &runner, atomic).await;
            let (home, other) = (fx.p("rv-home"), fx.p("rv-other"));
            fx.seed(&home, OPEN).await;
            fx.seed(&other, OPEN).await;
            // The control: an action's write on the same pair publishes, so the empty deltas below
            // are not a harness that never sees an event.
            let (mh, mo) = (fx.mark(&home).await, fx.mark(&other).await);
            let ops = format!("setbytes image/png c\nsetbytesat {other} image/png c");
            assert_eq!(fx.run("bob", "run", &home, &ops), ["ok", "ok"], "[{n}]");
            assert_eq!(fx.since(&home, &mh).await.names(), ["onChange"], "[{n}] control (bound)");
            assert_eq!(fx.since(&other, &mo).await.names(), ["onChange"], "[{n}] control (at)");

            let (mh, mo) = (fx.mark(&home).await, fx.mark(&other).await);
            let ops = format!(
                "setbytes image/png x\nsetbytesat {other} image/png x\nsetbytes application/json x\nsetbytesat {other} application/json x\nsetbytesn image/png {}",
                CAP + 1
            );
            let out = fx.run("bob", "frun", &home, &ops);
            assert!(out.iter().all(|l| l.starts_with("ERR:")), "[{n}] a function's writes are refused: {out:?}");
            let out = fx.run("bob", "run", &home, &ops.lines().skip(2).collect::<Vec<_>>().join("\n"));
            assert!(
                out.iter().all(|l| l.starts_with("ERR:")),
                "[{n}] a JSON type and an oversize value are refused: {out:?}"
            );
            for (path, m) in [(&home, &mh), (&other, &mo)] {
                let d = fx.since(path, m).await;
                assert!(d.events.is_empty(), "[{n}] {path}: refused verb writes publish nothing: {:?}", d.names());
                assert_eq!(d.hooks(), (0, 0, 0), "[{n}] {path}");
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Hook recursion, quota ordering, and the switches
// ---------------------------------------------------------------------------------------------

impl Fx {
    /// `obj-probe` as an `onChange` hook (bob's) on `{root}d/{id}`. The probe runs the hooked
    /// object's `hook-ops`, so an object that holds `setbytes ...` rewrites its own bytes each time
    /// it changes.
    async fn probe_hook(&self, probe: &[u8], who: &str) -> String {
        let pattern = format!("{}d", self.root);
        let q = format!("verb={pattern}/{{id}}:onChange&kind=action&exec=public&object=allow&wall_ms=30000");
        let t = if who == "alice" { &self.alice } else { &self.bob };
        let r =
            self.call("POST", &format!("modules?{q}"), Some(t), Some("application/wasm"), probe.to_vec(), &[]).await;
        assert_eq!(r.status, StatusCode::CREATED, "deploy the probe hook: {}", r.body);
        pattern
    }
}

/// A hook that rewrites its own object's bytes re-enters itself, and `MAX_HOOK_DEPTH` ends the
/// chain: one binary PUT runs the hook four times and publishes five `onChange` events (the PUT's
/// and one per run). A JSON write by the same hook has the same bound.
async fn br14_a_hook_that_writes_bytes_is_bounded_by_the_hook_depth() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), &probe, &runner, false).await;
        let pattern = fx.probe_hook(&probe, "bob").await;
        let (bin, json) = (format!("{pattern}/bin"), format!("{pattern}/json"));
        for (path, ops) in [(&bin, "setbytes text/plain again"), (&json, "set k again")] {
            let body = format!(r#"{{"hook-ops":"{ops}","$policy":{OPEN}}}"#);
            fx.must_put_json(&fx.alice, path, &body).await;
        }
        let (mb, mj) = (fx.events(&bin).len(), fx.events(&json).len());
        let r = fx.put_bin(&fx.alice, &bin, "image/png", PNG).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        fx.must_put_json(&fx.alice, &json, &format!(r#"{{"hook-ops":"set k again","k":"first","$policy":{OPEN}}}"#))
            .await;
        let eb: Vec<String> = fx.events(&bin).split_off(mb).into_iter().map(|e| e.0).collect();
        let ej: Vec<String> = fx.events(&json).split_off(mj).into_iter().map(|e| e.0).collect();
        assert_eq!(eb, ["onChange"; 5], "[{n}] one PUT, four hook runs, five events");
        assert_eq!(ej, eb, "[{n}] the JSON write has the same bound");
    }
}

/// The bytes are held before the reaction runs, so a hook that writes bytes checks the cap
/// against holdings that already include the write that fired it. Every run uses its own owner,
/// because the PostgreSQL tally is durable and shared.
async fn br15_the_bytes_are_held_before_the_reaction() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    // Control: a cap of exactly 120 holds both writes (a double count of the PUT would not), so the
    // hook's write is not refused for any other reason.
    for b in crate::tests::storage_quota_tests::backends(120) {
        let n = b.name;
        let (fx, who) = Fx::new_owned(b.store.clone(), &probe, &runner).await;
        let pattern = fx.probe_hook(&probe, "alice").await;
        let o = format!("{pattern}/q");
        let sixty = "z".repeat(60);
        let body = format!(r#"{{"hook-ops":"setbytesat {pattern}/q2 text/plain {sixty}","$policy":{OPEN}}}"#);
        fx.must_put_json(&fx.alice, &o, &body).await;
        let r = fx.put_bin(&fx.alice, &o, "image/png", &[7u8; 60]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        let q2 = format!("{pattern}/q2");
        assert_eq!(
            fx.get_bytes_len(&q2),
            Some(60),
            "[{n}] control: under a cap that fits both, the hook's write lands"
        );
        assert_eq!(b.store.owner_stored_bytes(&who).expect("held"), 120, "[{n}] control: both writes are held");
    }
    for b in crate::tests::storage_quota_tests::backends(100) {
        let n = b.name;
        let (fx, who) = Fx::new_owned(b.store.clone(), &probe, &runner).await;
        let pattern = fx.probe_hook(&probe, "alice").await;
        let o = format!("{pattern}/q");
        let sixty = "z".repeat(60);
        // The hook writes a second object: a rewrite of its own would replace the held bytes, not add.
        let body = format!(r#"{{"hook-ops":"setbytesat {pattern}/q2 text/plain {sixty}","$policy":{OPEN}}}"#);
        fx.must_put_json(&fx.alice, &o, &body).await;
        let m = fx.events(&o).len();
        let r = fx.put_bin(&fx.alice, &o, "image/png", &[7u8; 60]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.body);
        let names: Vec<String> = fx.events(&o).split_off(m).into_iter().map(|e| e.0).collect();
        assert_eq!(names, ["onChange"], "[{n}] the PUT publishes its event");
        let q2 = format!("{pattern}/q2");
        assert!(
            b.store.get_attrs(&q2).expect("get_attrs").is_empty(),
            "[{n}] the hook's 60 bytes do not fit beside the PUT's 60, so its write is refused"
        );
        assert_eq!(b.store.owner_stored_bytes(&who).expect("held"), 60, "[{n}] the PUT's 60 bytes are held, once");
        // The hook's own operation, made directly as the owner, is refused for the storage quota, so
        // that is why the hook's was; the detail tells the storage cap from the call and object caps.
        let op = format!("setbytesat {q2} text/plain {sixty}");
        let out = fx.run(&who, "run", &fx.p("direct"), &op);
        assert!(
            out[0].starts_with("ERR:quota") && out[0].contains("storage quota"),
            "[{n}] the refusal is the storage quota: {out:?}"
        );
    }
}

/// Refusals that precede the write fire nothing for a binary write: the storage quota (`429`, data
/// plane and verb) and the governed-creation gate.
async fn br16_quota_and_governed_creation_refusals_fire_nothing() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in crate::tests::storage_quota_tests::backends(100) {
        let n = b.name;
        let mut fx = Fx::new_with(b.store.clone(), &probe, &runner, false, |e| e.set_governed_creation(true)).await;
        // Its own owner: the PostgreSQL tally is durable and shared.
        let who = format!("alice{}", fx.root);
        fx.alice = token(&who);
        let o = fx.p("quota");
        fx.seed(&o, OPEN).await;
        let m = fx.mark(&o).await;
        fx.must_put_bin(&fx.alice, &o, PNG).await;
        assert_eq!(fx.since(&o, &m).await.names(), ["onChange"], "[{n}] control: a write under the cap publishes");

        let m = fx.mark(&o).await;
        let r = fx.put_bin(&fx.alice, &o, "image/png", &[1u8; 200]).await;
        assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "[{n}] {}", r.body);
        let out = fx.run(&who, "run", &o, "setbytesn image/png 200");
        assert!(out[0].starts_with("ERR:quota"), "[{n}] a verb's write is refused too: {out:?}");
        let d = fx.since(&o, &m).await;
        assert!(d.events.is_empty() && d.hooks() == (0, 0, 0), "[{n}] a quota refusal fires nothing: {:?}", d.names());

        let free = fx.p("free");
        let m = fx.mark(&free).await;
        let r = fx.put_bin(&fx.bob, &free, "image/png", PNG).await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "[{n}] a binary write cannot create under governed creation: {}",
            r.body
        );
        let d = fx.since(&free, &m).await;
        assert!(
            d.events.is_empty() && d.hooks() == (0, 0, 0),
            "[{n}] a governed-creation refusal fires nothing: {:?}",
            d.names()
        );
    }
}

/// `RESTACT_LIFECYCLE_HOOKS=off` keeps the events and runs no hook; `RESTACT_DISABLE_EVENTS`
/// publishes nothing and still runs the hook. A binary write follows both as a JSON write does.
async fn br17_the_hook_and_event_switches_apply_to_binary_writes() {
    let (Some(probe), Some(runner)) = (have_probe(), have_runner()) else { return };
    for b in backends() {
        let n = b.name;
        let off = Fx::new_with(b.store.clone(), &probe, &runner, false, |e| e.set_hooks_enabled(false)).await;
        let o = off.p("hooks-off");
        let m = off.mark(&o).await;
        assert_eq!(off.put_bin(&off.alice, &o, "image/png", PNG).await.status, StatusCode::CREATED, "[{n}]");
        let d = off.since(&o, &m).await;
        assert_eq!(d.names(), ["onCreate"], "[{n}] hooks off: the event is still published");
        assert_eq!(d.hooks(), (0, 0, 0), "[{n}] hooks off: no hook runs");

        let quiet = Fx::new_with(b.store.clone(), &probe, &runner, false, |e| e.set_events_enabled(false)).await;
        let o = quiet.p("events-off");
        let m = quiet.mark(&o).await;
        assert_eq!(quiet.put_bin(&quiet.alice, &o, "image/png", PNG).await.status, StatusCode::CREATED, "[{n}]");
        let d = quiet.since(&o, &m).await;
        assert!(d.events.is_empty(), "[{n}] events off: nothing is published: {:?}", d.names());
        assert_eq!(d.hooks(), (1, 0, 0), "[{n}] events off: the hook still runs");
    }
}

#[tokio::test]
async fn br1_to_br7_data_plane_and_embedder_binary_reactions() {
    crate::tests::test_support::run_async_cases!(
        br1_data_plane_binary_put_publishes_create_then_change,
        br2_data_plane_binary_put_fires_the_hooks,
        br3_binary_put_respects_the_registrant_read_gate,
        br4_embedding_api_blob_put_publishes_and_fires,
        br5_switching_between_json_and_binary_is_a_change,
        br6_delete_of_a_binary_object_is_an_ordinary_delete,
        br7_refused_data_plane_binary_writes_fire_nothing,
    );
}

#[tokio::test]
async fn br8_to_br12_verb_set_bytes_and_atomic_reactions() {
    crate::tests::test_support::run_async_cases!(
        br8_verb_set_bytes_on_the_bound_object_publishes_and_fires,
        br9_a_frame_with_set_and_set_bytes_reacts_once,
        br10_verb_set_bytes_at_reacts_per_consistency_level,
        br10b_verb_set_bytes_at_creating_an_object_publishes_on_create,
        br11_atomic_frame_reacts_once_per_changed_object_and_a_trap_for_none,
        br12_a_trapped_conditional_frame_publishes_nothing_for_the_bound_object,
    );
}

#[tokio::test]
async fn br13_to_br17_refusals_hook_depth_ordering_and_switches() {
    crate::tests::test_support::run_async_cases!(
        br13_refused_verb_binary_writes_fire_nothing,
        br14_a_hook_that_writes_bytes_is_bounded_by_the_hook_depth,
        br15_the_bytes_are_held_before_the_reaction,
        br16_quota_and_governed_creation_refusals_fire_nothing,
        br17_the_hook_and_event_switches_apply_to_binary_writes,
    );
}
