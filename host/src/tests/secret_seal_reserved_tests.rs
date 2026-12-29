//! While a secrets mount is set the verb name `seal` is the server's at every path (ADR-0087): off the mount a call is
//! `404` `not-found` whatever is stored there, nothing of it is kept, and a definition stored before can only be removed.
//!
//! One filter selects the file: cargo test -p restactd --lib secret_seal_reserved_tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::json;
use tracing_subscriber::layer::SubscriberExt;

use crate::policy::{ObjectBinding, Subject};
use crate::shared_state::IdemOutcome;
use crate::store::Store;
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::grants_tests::{backends_own_db, token, Backend};
use crate::tests::secret_seal_registry_tests::{pdef, uploaded};
use crate::tests::secret_seal_tests::*;
use crate::wasm_exec::{NativeVerbSpec, VerbKind};

/// The mount as the registry renders it.
const ROUTE: &str = "{id}/secrets/{id}:seal";
const VALUE: &str = "sk-canary-reserved-9Jq4";

/// Stored placements of a `seal`, each with the paths off the mount that it would answer.
const PLACEMENTS: [(&str, &str, &[&str]); 4] = [
    ("deeper", "{a}/secrets/{b}/sub:seal", &["a/secrets/b/sub"]),
    ("shallower", "{t}:seal", &["zz", "a/secrets/b/c"]),
    ("at the root", ":seal", &["q/r", ""]),
    ("at the mount's own pattern", "{t}/secrets/{n}:seal", &["a/secrets/b/c"]),
];

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

/// `wat_unique` with its input buffer clear of the result area, so a call with a body returns rather than traps.
fn runnable(i: usize) -> Vec<u8> {
    let w = crate::tests::invocation_memory_tests::verb_wat(0, 1, 0)
        .replace("(result i32) i32.const 0)\n", "(result i32) i32.const 4096)\n")
        .replace(
            "      i32.const 0))\n  (core instance $d",
            &format!("      (drop (i32.const {i})) i32.const 0))\n  (core instance $d"),
        );
    wat::parse_str(&w).expect("wat")
}

async fn upload(r: &Rig, route: &str, who: &str, i: usize) -> R {
    let uri = format!("/act/modules?verb={}&kind=action&exec=public&wall_ms=30000", enc(route));
    let mut q = Req::new("POST", &uri).by(who).header("content-type", "application/wasm");
    q.body = runnable(i);
    send(r, q).await
}

/// A host over `store` holding `routes`, each stored by alice before the mount is pinned. `mount` false: none at all.
async fn host(store: Arc<dyn Store>, mount: bool, routes: &[&str]) -> Rig {
    let opts = Opts { store: Some(store), no_mount: !mount, late_pin: true, ..Default::default() };
    let r = rig_with(opts, |_| {});
    for (i, route) in routes.iter().enumerate() {
        let up = upload(&r, route, "alice", 2000 + i).await;
        assert_eq!(up.status, StatusCode::CREATED, "setup {route}: {}", up.text);
    }
    if mount {
        r.exec.pin_secret_seal(MOUNT);
    }
    r
}

fn mem() -> Arc<dyn Store> {
    Arc::new(crate::store::MemStore::new())
}

/// Every file under `dir` that holds `needle`, raw or base64.
fn files_holding(dir: &std::path::Path, needle: &str) -> Vec<std::path::PathBuf> {
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(needle);
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            found.extend(files_holding(&path, needle));
        } else if let Ok(bytes) = std::fs::read(&path) {
            let holds = |n: &[u8]| bytes.windows(n.len()).any(|w| w == n);
            if holds(needle.as_bytes()) || holds(encoded.as_bytes()) {
                found.push(path);
            }
        }
    }
    found
}

/// The calls a mistaken client could send to `path`; `key` is fresh per call.
fn calls(path: &str, key: &str) -> Vec<Req> {
    let target = format!("/act/{path}:seal");
    let post = Req::new("POST", &target)
        .header("idempotency-key", &format!("\"{key}\""))
        .header("prefer", "respond-async")
        .json(json!({"value": VALUE}).to_string());
    vec![
        post,
        Req::new("GET", &format!("{target}?value={VALUE}")),
        Req::new("HEAD", &target),
        Req::new("OPTIONS", &target),
    ]
}

fn as_caller(q: Req, token: &Option<String>) -> Req {
    match token {
        Some(t) => q.with_token(t),
        None => q,
    }
}

async fn operations(r: &Rig, who: &str) -> String {
    send(r, Req::new("GET", "/operations").by(who)).await.text
}

/// alice (who stored the verbs), another user, nobody, and a delegated token.
async fn callers(r: &Rig) -> Vec<(&'static str, Option<&'static str>, Option<String>)> {
    vec![
        ("the owner", Some("alice"), Some(token("alice"))),
        ("another user", Some("bob"), Some(token("bob"))),
        ("anonymous", None, None),
        ("a delegated token", Some("alice"), Some(delegated(r, json!({"read_only": false})).await)),
    ]
}

// ---- calls off the mount --------------------------------------------------------------------------

async fn off_mount_leg(be: &Backend) {
    crate::server::access_log::LOG_INVOCATIONS_HERE.set(true);
    let mut lines = Vec::new();
    let layer = CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let name = be.name;
    let paths: Vec<&str> = PLACEMENTS.iter().flat_map(|p| p.2.iter().copied()).collect();

    // What each call answers where nothing is stored: every host below must answer the same.
    let empty = host(mem(), true, &[]).await;
    let mut baseline = std::collections::HashMap::new();
    for (who, _, tok) in callers(&empty).await {
        for path in &paths {
            for q in calls(path, "base") {
                let method = q.method;
                let res = send(&empty, as_caller(q, &tok)).await;
                assert_eq!(
                    res.status,
                    StatusCode::NOT_FOUND,
                    "[{name}] none stored, {who} {method} {path:?}: {}",
                    res.text
                );
                if method != "HEAD" {
                    assert_eq!(res.code(), "not-found", "[{name}] none stored, {who} {method} {path:?}: {}", res.text);
                }
                baseline.insert((who, method, *path), res.text);
            }
        }
    }

    for (i, (what, route, off)) in PLACEMENTS.iter().enumerate() {
        let r = host(be.store.clone(), true, &[route]).await;
        let before = (operations(&r, "alice").await, operations(&r, "bob").await);
        let records = r.store.deployments().expect("deployments").len();
        for (n, (who, sub, tok)) in callers(&r).await.into_iter().enumerate() {
            for (p, path) in off.iter().enumerate() {
                let key = format!("k{i}-{n}-{p}");
                for q in calls(path, &key) {
                    let method = q.method;
                    let res = send(&r, as_caller(q, &tok)).await;
                    let at = format!("[{name}] stored {what}, {who} {method} {path:?}");
                    assert_eq!(res.status, StatusCode::NOT_FOUND, "{at}: {}", res.text);
                    assert_eq!(Some(&res.text), baseline.get(&(who, method, *path)), "{at}: tells what is stored");
                    // `OPTIONS` is answered earlier and writes no line; a `HEAD` arrives as a `GET`.
                    if method == "OPTIONS" {
                        continue;
                    }
                    let logged_as = if method == "HEAD" { "GET" } else { method };
                    let subject = sub.unwrap_or("anonymous");
                    lines.push(format!("access method={logged_as} path=/act/{path}:seal subject={subject} status=404"));
                }
                if let Some(sub) = sub {
                    let claim = format!("{sub}\0{path}:seal\0\"{key}\"");
                    assert!(
                        matches!(r.st.shared.idem_claim(&claim), IdemOutcome::Claimed),
                        "[{name}] stored {what}, {who}: a key was claimed for {path:?}"
                    );
                }
            }
        }
        assert_eq!(
            (operations(&r, "alice").await, operations(&r, "bob").await),
            before,
            "[{name}] {what}: an operation"
        );
        assert_eq!(r.store.deployments().expect("deployments").len(), records, "[{name}] {what}");
        assert!(r.backend.puts().is_empty(), "[{name}] {what}: the value reached the secrets backend");
        if let Some(dir) = be.dir() {
            let held = files_holding(dir, VALUE);
            assert!(held.is_empty(), "[{name}] {what}: store files hold the value: {held:?}");
        }
        // The next placement reuses the store.
        for rec in r.store.deployments().expect("deployments") {
            r.store.delete_deployment(&rec.route).expect("clean up");
        }
    }
    let events = layer.events();
    let logged = format!("{:?}", events.iter().map(|e| e.fields.clone()).collect::<Vec<_>>());
    assert!(!logged.contains(VALUE), "[{name}] a log line holds the value");
    for line in lines {
        let seen = events
            .iter()
            .any(|e| e.target == crate::telemetry::facade::TARGET_ACCESS && e.fields.get("message") == Some(&line));
        assert!(seen, "[{name}] no access-log line {line:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_off_the_mount_is_404_and_keeps_nothing() {
    for be in backends_own_db().await {
        off_mount_leg(&be).await;
    }
}

/// Without a mount the same stored verbs run, and a keyed call keeps its claim.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_mount_a_stored_seal_runs_and_keeps_its_claim() {
    for (i, (what, route, off)) in PLACEMENTS.iter().enumerate() {
        let r = host(mem(), false, &[route]).await;
        for (p, path) in off.iter().enumerate() {
            let q = Req::new("POST", &format!("/act/{path}:seal")).by("bob").json("{}");
            let res = send(&r, q).await;
            assert_eq!(res.status, StatusCode::OK, "stored {what}, {path:?}: {}", res.text);
            let key = format!("c{i}-{p}");
            let q = Req::new("POST", &format!("/act/{path}:seal"))
                .by("bob")
                .header("idempotency-key", &format!("\"{key}\""))
                .json("{}");
            assert_eq!(send(&r, q).await.status, StatusCode::OK, "stored {what}, {path:?}");
            let claim = format!("bob\0{path}:seal\0\"{key}\"");
            assert!(!matches!(r.st.shared.idem_claim(&claim), IdemOutcome::Claimed), "control: {what} claims a key");
        }
    }
}

/// The two refusals the credential alone decides stay first, and a bad credential is `401`.
#[tokio::test(flavor = "multi_thread")]
async fn credential_refusals_come_before_the_404() {
    let r = host(mem(), true, &["{a}/secrets/{b}/sub:seal"]).await;
    let read_only = delegated(&r, json!({"read_only": true})).await;
    let sub = sub_token("a/");
    for path in ["a/secrets/b/sub", "a/b"] {
        for (what, tok, status, code) in [
            ("a read-only grant", read_only.as_str(), StatusCode::FORBIDDEN, "delegation-bound"),
            ("a sub-token", sub.as_str(), StatusCode::FORBIDDEN, "forbidden"),
            ("a bad credential", "not-a-token", StatusCode::UNAUTHORIZED, "unauthorized"),
        ] {
            let q = Req::new("POST", &format!("/act/{path}:seal")).with_token(tok).json("{}");
            let res = send(&r, q).await;
            assert_eq!(res.status, status, "{what} {path}: {}", res.text);
            if status == StatusCode::FORBIDDEN {
                assert_eq!(res.code(), code, "{what} {path}: {}", res.text);
            }
        }
    }
}

/// Another spelling of the name: percent-encoded is the same name, another case is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_percent_encoded_seal_is_reserved_and_another_case_is_not() {
    for mount in [false, true] {
        let held: &[&str] = if mount { &["a/b:sEal"] } else { &["a/b:sEal", "a/b:seal"] };
        let r = host(mem(), mount, held).await;
        let call = |verb: &str| Req::new("POST", &format!("/act/a/b:{verb}")).by("bob").json("{}");
        assert_eq!(send(&r, call("sEal")).await.status, StatusCode::OK, "mount={mount}: :sEal is ordinary");
        let res = send(&r, call("%73eal")).await;
        if mount {
            assert_eq!((res.status, res.code()), (StatusCode::NOT_FOUND, "not-found"), "{}", res.text);
            let up = upload(&r, "a/b:%73eal", "alice", 2100).await;
            assert_eq!((up.status, up.code()), (StatusCode::FORBIDDEN, "forbidden"), "{}", up.text);
        } else {
            assert_eq!(res.status, StatusCode::OK, "without a mount: {}", res.text);
        }
    }
}

// ---- writes -------------------------------------------------------------------------------------

const EVERYWHERE: [&str; 5] =
    ["{t}/secrets/{n}/sub:seal", "{t}:seal", ":seal", "app/{x}/y:seal", "{t}/secrets/{n}:seal"];

/// Every write that would define or change `route`.
async fn writes(r: &Rig, route: &str, i: usize) -> Vec<(&'static str, R)> {
    let e = enc(route);
    let put = |prop: &str, body: &str| Req::new("PUT", &format!("/act/{e}/{prop}")).by("alice").json(body);
    let mut code = Req::new("PUT", &format!("/act/{e}/code")).by("alice").header("content-type", "application/wasm");
    code.body = runnable(i + 1);
    let rollback = Req::new("POST", &format!("/act/{e}/rollback")).by("alice").json(json!({"sha256": "x"}).to_string());
    vec![
        ("POST /act/modules", upload(r, route, "alice", i).await),
        ("PUT :verb/code", send(r, code).await),
        ("PUT :verb/policy", send(r, put("policy", r#"{"execute":["public"]}"#)).await),
        ("PUT :verb/props", send(r, put("props", "[]")).await),
        ("POST :verb/rollback", send(r, rollback).await),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn every_write_of_a_seal_is_refused_as_reserved() {
    // Control: without a mount the deploy is accepted.
    for (i, route) in EVERYWHERE.into_iter().enumerate() {
        let r = host(mem(), false, &[]).await;
        let up = upload(&r, route, "alice", 2300 + i).await;
        assert_eq!(up.status, StatusCode::CREATED, "{route}: {}", up.text);
    }
    for stored in [false, true] {
        for (i, route) in EVERYWHERE.into_iter().enumerate() {
            let held: &[&str] = if stored { std::slice::from_ref(&route) } else { &[] };
            let r = host(mem(), true, held).await;
            let before = r.store.deployments().expect("deployments").len();
            for (door, res) in writes(&r, route, 2200 + 10 * i).await {
                let at = format!("{route} stored={stored} {door}");
                assert_eq!(res.status, StatusCode::FORBIDDEN, "{at}: {}", res.text);
                assert_eq!(res.code(), "forbidden", "{at}: {}", res.text);
                assert!(res.detail().contains("reserved"), "{at}: the detail says the name is reserved: {}", res.text);
            }
            assert_eq!(r.store.deployments().expect("deployments").len(), before, "{route} stored={stored}");
        }
    }
}

/// A stored definition's other properties are not served.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_seal_is_not_readable() {
    for route in EVERYWHERE {
        for mount in [false, true] {
            let r = host(mem(), mount, &[route]).await;
            for prop in ["code", "policy", "meta"] {
                // The mount's own pattern answers for the server's verb under a mount, `?meta` included.
                if mount && route == "{t}/secrets/{n}:seal" && prop == "meta" {
                    continue;
                }
                let res = send(&r, Req::new("GET", &format!("/act/{}/{prop}", enc(route))).by("alice")).await;
                let want = if mount { StatusCode::NOT_FOUND } else { StatusCode::OK };
                assert_eq!(res.status, want, "{route} :{prop} mount={mount}: {}", res.text);
            }
        }
    }
}

// ---- removal ------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_seal_is_removed_by_its_owner_alone_wherever_it_is() {
    use StatusCode as S;
    let cases = [
        ("no If-Match", Some("alice"), None, S::NO_CONTENT),
        ("its own etag", Some("alice"), Some("own"), S::NO_CONTENT),
        ("any etag", Some("alice"), Some("*"), S::NO_CONTENT),
        ("a wrong etag", Some("alice"), Some("\"deadbeef\""), S::PRECONDITION_FAILED),
        ("another user", Some("bob"), None, S::FORBIDDEN),
        ("anonymous", None, None, S::UNAUTHORIZED),
    ];
    for route in EVERYWHERE {
        for (what, who, if_match, want) in cases {
            let r = host(mem(), true, &[route]).await;
            let stored = r.store.deployments().expect("deployments");
            let sha = stored.first().expect("stored").sha256.clone();
            let mut q = Req::new("DELETE", &format!("/act/{}/code", enc(route)));
            if let Some(who) = who {
                q = q.by(who);
            }
            if let Some(v) = if_match {
                let v = if v == "own" { format!("\"{sha}\"") } else { v.to_string() };
                q = q.header("if-match", &v);
            }
            let res = send(&r, q).await;
            assert_eq!(res.status, want, "{route}, {what}: {}", res.text);
            let held = r.store.deployments().expect("deployments").len();
            assert_eq!(held, usize::from(want != S::NO_CONTENT), "{route}, {what}");
        }
        // With none stored there is nothing to delete.
        let r = host(mem(), true, &[]).await;
        let res = send(&r, Req::new("DELETE", &format!("/act/{}/code", enc(route))).by("alice")).await;
        assert_eq!(res.status, S::NOT_FOUND, "{route}, none stored: {}", res.text);
    }
}

// ---- what is listed -----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn only_the_mounts_own_seal_is_listed() {
    for mount in [false, true] {
        let r = host(mem(), mount, &EVERYWHERE).await;
        let doc = send(&r, Req::new("GET", "/.well-known/restact").by("alice")).await;
        let mut routes: Vec<&str> = doc.json["verbs"]
            .as_array()
            .expect("verbs")
            .iter()
            .filter_map(|v| v["route"].as_str())
            .filter(|r| r.ends_with(":seal"))
            .collect();
        routes.sort_unstable();
        let oas = send(&r, Req::new("GET", "/openapi.json").by("alice")).await;
        let paths: Vec<&String> =
            oas.json["paths"].as_object().expect("paths").keys().filter(|k| k.ends_with(":seal")).collect();
        let alice = who("alice");
        let shaped = |path: &str| r.exec.ctx().object_shape(path, &alice).verbs.contains(&"seal".to_string());
        if mount {
            assert_eq!(routes, [ROUTE], "discovery");
            assert_eq!(paths.len(), 1, "/openapi.json: {paths:?}");
            for path in ["a", "a/secrets/b/sub", "a/secrets/b/c", "app/1/y"] {
                assert!(!shaped(path), "?meta of {path} lists seal");
            }
        } else {
            assert!(routes.len() >= EVERYWHERE.len(), "control: {routes:?}");
            assert!(paths.len() > 1, "control: {paths:?}");
            assert!(shaped("app/1/y"), "control: ?meta lists an ordinary seal");
        }
    }
}

// ---- composition, hooks and firings -------------------------------------------------------------

/// A native verb that composes `target` and records "ran" or the refusal's code.
fn composer(
    exec: &crate::wasm_exec::WasmtimeExecutor,
    route: &str,
    edge: &str,
    target: &'static str,
    owner_run: bool,
    seen: Arc<Mutex<Vec<String>>>,
) {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, public_policy("alice"));
    spec.granted_compose = true;
    spec.allowed_calls = [edge.to_string()].into_iter().collect();
    spec.runs_as_owner = owner_run;
    exec.register_native_verb(
        route,
        spec,
        Arc::new(move |ctx| {
            let out = match ctx.compose(target, b"{}".to_vec()) {
                Ok(_) => "ran".to_string(),
                Err(e) => e.code,
            };
            seen.lock().unwrap().push(out.clone());
            Ok(out.into_bytes())
        }),
    );
}

/// A stored `seal` two segments deep, off the mount, and a path where nothing is stored.
const STORED: &str = "c/{n}:seal";
const TARGETS: [(&str, &str); 2] = [("stored", "c/d:seal"), ("absent", "e/f/g/h:seal")];

#[tokio::test(flavor = "multi_thread")]
async fn a_composed_call_off_the_mount_is_not_found() {
    for mount in [false, true] {
        let hook: Arc<Mutex<Vec<String>>> = Default::default();
        let seen: Arc<Mutex<Vec<String>>> = Default::default();
        let opts = Opts { no_mount: !mount, late_pin: true, ..Default::default() };
        let r = rig_with(opts, |e| {
            for (what, target) in TARGETS {
                for (edge_name, edge) in [("exact", target), ("star", "*:seal")] {
                    for (run_name, owner_run) in [("caller", false), ("owner", true)] {
                        let route = format!("x/{what}{edge_name}{run_name}:go");
                        composer(e, &route, edge, target, owner_run, seen.clone());
                    }
                }
            }
            composer(e, "hk/{id}:onCreate", "c/d:seal", "c/d:seal", false, hook.clone());
        });
        let up = upload(&r, STORED, "alice", 2400).await;
        assert_eq!(up.status, StatusCode::CREATED, "setup: {}", up.text);
        if mount {
            r.exec.pin_secret_seal(MOUNT);
        }
        for (what, _) in TARGETS {
            for name in ["exactcaller", "exactowner", "starcaller", "starowner"] {
                let res = send(&r, Req::new("POST", &format!("/act/x/{what}{name}:go")).by("alice").json("{}")).await;
                assert_eq!(res.status, StatusCode::OK, "{what} {name}: {}", res.text);
                let want = match (mount, what) {
                    (true, _) => "not-found",
                    (false, "stored") => "ran",
                    (false, _) => "verb-not-deployed",
                };
                assert_eq!(res.text, want, "mount={mount} {what} {name}");
            }
        }
        let put = send(&r, put_req("hk/1", json!({"k": "v"}))).await;
        assert_eq!(put.status, StatusCode::CREATED, "{}", put.text);
        let want = if mount { "not-found" } else { "ran" };
        assert_eq!(*hook.lock().unwrap(), [want], "mount={mount}: the onCreate hook");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn registrations_on_a_seal_off_the_mount() {
    for mount in [false, true] {
        let opts = Opts { no_mount: !mount, late_pin: true, ..Default::default() };
        let r = rig_with(opts, |_| {});
        let up = upload(&r, STORED, "alice", 2500).await;
        assert_eq!(up.status, StatusCode::CREATED, "setup: {}", up.text);
        let register = |target: &str| {
            let body = json!({"target": target, "intervalSeconds": 10}).to_string();
            Req::new("POST", "/act/schedules").by("alice").json(body)
        };
        let existing = send(&r, register("c/d:seal")).await;
        assert_eq!(existing.status, StatusCode::CREATED, "setup: {}", existing.text);
        let id = existing.json["id"].as_str().expect("id").to_string();
        if mount {
            r.exec.pin_secret_seal(MOUNT);
        }

        let fired = crate::registrations::fire_due_schedules(&r.st, crate::store::now_unix() + 3600).await;
        assert_eq!(fired, 1, "setup: the schedule is due");
        r.st.regs.firings_idle().await;
        let rec = send(&r, Req::new("GET", &format!("/act/schedules/{id}")).by("alice")).await;
        let want = if mount { "error" } else { "ok" };
        assert_eq!(rec.json["lastOutcome"], want, "mount={mount}: {}", rec.text);

        for target in ["c/d:seal", "e/f/g/h:seal"] {
            let res = send(&r, register(target)).await;
            if mount {
                let got = (res.status, res.code());
                assert_eq!(got, (StatusCode::BAD_REQUEST, "invalid-input"), "{target}: {}", res.text);
            } else if target == "c/d:seal" {
                assert_eq!(res.status, StatusCode::CREATED, "control: {}", res.text);
            }
        }
        // The owner can still delete the one that exists.
        let del = send(&r, Req::new("DELETE", &format!("/act/schedules/{id}")).by("alice")).await;
        assert!(del.status.is_success(), "{}", del.text);
    }
}

// ---- the boot warning ---------------------------------------------------------------------------

/// The warnings logged for `paths`, each holding a stored `seal`.
fn boot_warnings(paths: &[String]) -> Vec<String> {
    let layer = CaptureLayer::new();
    let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let r = rig_with(Opts { late_pin: true, ..Default::default() }, |_| {});
    for path in paths {
        let route = format!("{path}:seal");
        let object = route.trim_end_matches(":seal");
        r.exec.registry().insert(object, "seal", crate::tests::secret_seal_registry_tests::uploaded(Vec::new()));
    }
    crate::secrets::warn_shadowed_seal(&r.exec.pin_secret_seal(MOUNT));
    layer
        .events()
        .iter()
        .filter(|e| e.level == "WARN")
        .filter_map(|e| e.fields.get("message").cloned())
        .filter(|m| m.contains("seal"))
        .collect()
}

#[test]
fn start_up_warns_once_for_each_stored_seal_and_caps_the_list() {
    let paths = ["notes/{n}", "{t}/secrets/{n}", "", "a"].map(String::from);
    let mut got = boot_warnings(&paths);
    got.sort();
    let line = |route: &str| {
        format!(
            "warning: the name seal is reserved while a secrets mount is set; the stored verb {route} is not served"
        )
    };
    let mut want = vec![line("notes/{id}:seal"), line("{id}/secrets/{id}:seal"), line(":seal"), line("a:seal")];
    want.sort();
    assert_eq!(got, want);
    let many: Vec<String> = (0..25).map(|i| format!("notes/n{i:02}")).collect();
    let got = boot_warnings(&many);
    assert_eq!(got.len(), 21, "20 lines and the count of the rest: {got:?}");
    assert!(got[20].contains("5 more"), "{}", got[20]);
}

// ---- where a stored `seal` is named ---------------------------------------------------------------

/// Another verb's overlap report names a reserved route only to a caller who may manage it (ADR-0220).
#[tokio::test(flavor = "multi_thread")]
async fn an_overlap_names_a_reserved_route_to_its_manager_alone() {
    let r = rig();
    let up = upload(&r, "zz/{id}:go", "alice", 2100).await;
    assert_eq!(up.status, StatusCode::CREATED, "{}", up.text);
    let props = format!("/act/{}/props", enc("zz/{id}:go"));
    let rule = |ty: &str| json!({"dataProperties": [{"name": "r", "type": ty}]}).to_string();
    let saved = send(&r, Req::new("PUT", &props).by("alice").json(rule("number"))).await;
    assert_eq!(saved.status, StatusCode::NO_CONTENT, "{}", saved.text);
    // Readable by everyone, managed by its owner alone.
    r.exec.registry().insert("zz/{id}", "seal", uploaded(vec![pdef("r")]));

    let history = format!("/act/{}/history", enc("zz/{id}:go"));
    let res = send(&r, Req::new("GET", &history).by("alice")).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text);
    assert_eq!(res.json["propertyOverlaps"][0]["name"], "r", "control: the overlap is reported: {}", res.text);
    assert!(!res.text.contains(":seal"), "the history names the reserved route: {}", res.text);
    let res = send(&r, Req::new("PUT", &props).by("alice").json(rule("string"))).await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.text);
    assert!(!res.text.contains(":seal"), "the refusal names the reserved route: {}", res.text);

    let up = upload(&r, "zz/{id}:theirs", "mallory", 2101).await;
    assert_eq!(up.status, StatusCode::CREATED, "{}", up.text);
    let theirs = format!("/act/{}/props", enc("zz/{id}:theirs"));
    let res = send(&r, Req::new("PUT", &theirs).by("mallory").json(rule("number"))).await;
    assert_eq!(res.status, StatusCode::CONFLICT, "{}", res.text);
    assert!(res.detail().contains("zz/{id}:seal"), "its owner learns what to delete: {}", res.text);
}

fn couple(r: &mut Rig) {
    Arc::get_mut(&mut r.st).expect("one holder").object_binding = ObjectBinding::Strict;
}

/// `owner`'s object `zz/o`, then alice's `routes` on it, stored before the pin, under a coupled binding.
async fn anchored(owner: &str, routes: &[&str]) -> Rig {
    let mut r = rig_with(Opts { late_pin: true, ..Default::default() }, |_| {});
    let res = send(&r, Req::new("PUT", "/act/zz/o").by(owner).json("{}")).await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text);
    for (i, route) in routes.iter().enumerate() {
        let up = upload(&r, route, "alice", 2110 + i).await;
        assert_eq!(up.status, StatusCode::CREATED, "setup {route}: {}", up.text);
    }
    r.exec.pin_secret_seal(MOUNT);
    couple(&mut r);
    r
}

/// The refusal of an object delete leaves a reserved route out for a caller who may not manage it.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_delete_refusal_names_no_reserved_route() {
    for (routes, named) in [(&["zz/o:seal"][..], None), (&["zz/o:seal", "zz/o:zed"], Some("zz/o:zed"))] {
        let r = anchored("bob", routes).await;
        let res = send(&r, Req::new("DELETE", "/act/zz/o").by("bob")).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{routes:?}: {}", res.text);
        assert!(res.detail().contains("you may not manage"), "{routes:?}: {}", res.text);
        assert!(!res.text.contains(":seal"), "{routes:?}: the refusal names the reserved route: {}", res.text);
        if let Some(named) = named {
            assert!(res.detail().contains(named), "control: an ordinary verb is named: {}", res.text);
        }
    }
}

// ---- a stored `seal` is still a stored definition -------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn a_dormant_seal_counts_against_the_verb_cap() {
    let r = rig_with(Opts { late_pin: true, verb_cap: Some(2), ..Default::default() }, |_| {});
    let up = upload(&r, "zz/a:seal", "alice", 2120).await;
    assert_eq!(up.status, StatusCode::CREATED, "{}", up.text);
    r.exec.pin_secret_seal(MOUNT);
    let up = upload(&r, "zz/b:go", "alice", 2121).await;
    assert_eq!(up.status, StatusCode::CREATED, "control: the cap has room for one more: {}", up.text);
    let up = upload(&r, "zz/c:go", "alice", 2122).await;
    assert_eq!((up.status, up.code()), (StatusCode::TOO_MANY_REQUESTS, "quota"), "{}", up.text);
    let del = send(&r, Req::new("DELETE", "/act/zz/a:seal/code").by("alice")).await;
    assert_eq!(del.status, StatusCode::NO_CONTENT, "{}", del.text);
    let up = upload(&r, "zz/c:go", "alice", 2122).await;
    assert_eq!(up.status, StatusCode::CREATED, "removing it frees the slot: {}", up.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_an_object_removes_its_dormant_seal() {
    let r = anchored("alice", &["zz/o:seal"]).await;
    assert!(r.store.deployment("zz/o:seal").expect("read").is_some(), "setup: it is stored");
    let res = send(&r, Req::new("DELETE", "/act/zz/o").by("alice")).await;
    assert_eq!(res.status, StatusCode::NO_CONTENT, "{}", res.text);
    assert!(r.store.deployment("zz/o:seal").expect("read").is_none(), "the definition outlives its object");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_property_declared_off_the_mount_keeps_its_read_rule() {
    let r = rig_with(Opts::default(), |e| {
        let mut rule = pdef("hidden");
        rule.acl.read = vec![Subject::Owner];
        e.registry().insert("zz/{id}", "seal", uploaded(vec![rule]));
    });
    let body = json!({"hidden": 1, "shown": 2, "$policy": {"read": ["public"], "write": ["owner"]}});
    let res = send(&r, Req::new("PUT", "/act/zz/o").by("alice").json(body.to_string())).await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text);
    for (who, sees) in [("alice", true), ("bob", false)] {
        let res = send(&r, Req::new("GET", "/act/zz/o").by(who)).await;
        assert_eq!(res.status, StatusCode::OK, "{who}: {}", res.text);
        assert_eq!(res.json["shown"], 2, "{who}: control: {}", res.text);
        assert_eq!(res.json.get("hidden").is_some(), sees, "{who}: {}", res.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dormant_seal_can_be_reowned() {
    let r = host(mem(), true, &["zz:seal"]).await;
    assert!(matches!(r.exec.reown("zz:seal", "alice", "carol"), Some(Ok(_))), "the record moves");
    assert_eq!(r.store.deployment("zz:seal").expect("read").expect("stored").policy().owner, "carol");
    let call = send(&r, Req::new("POST", "/act/zz:seal").by("carol").json("{}")).await;
    assert_eq!(call.status, StatusCode::NOT_FOUND, "it stays unserved: {}", call.text);
    let del = send(&r, Req::new("DELETE", "/act/zz:seal/code").by("alice")).await;
    assert_eq!(del.status, StatusCode::FORBIDDEN, "{}", del.text);
    let del = send(&r, Req::new("DELETE", "/act/zz:seal/code").by("carol")).await;
    assert_eq!(del.status, StatusCode::NO_CONTENT, "{}", del.text);
    assert!(r.store.deployments().expect("deployments").is_empty());
}
