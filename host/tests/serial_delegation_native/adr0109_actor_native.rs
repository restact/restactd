//! ADR-0109 D11 -- a NATIVE verb's `NativeCtx::actor()` and a guest verb's `caller.actor()` both answer the
//! fixed string `delegated` on a host that does not disclose (ADR-0173 D4, D9); the native verb's
//! `real_actor()` answers the real actor, for server-side use only.
//!
//! A native verb needs an embedder `HostBuilder`, so this test re-executes ITSELF as the
//! embedding host: the parent spawns `current_exe() --exact host_child` with
//! `ACTOR_NATIVE_CHILD=1`; the child runs `restactd::run(builder)` (one native verb
//! registered, a stock JS runner for the guest verb) and the parent drives it over HTTP.
//! No fixed port: the child binds `127.0.0.1:0` and the parent reads the bound port off
//! the boot line.
//!
//! **Pinned API (the implementer follows it; escalate, do not weaken):**
//! `NativeCtx::actor(&self) -> Option<String>` -- what a guest reads in the same frame (`delegated` under a
//! delegation, none otherwise), ambient (no `NativeVerbSpec` grant); `NativeCtx::real_actor(&self) ->
//! Option<String>` -- the real actor id from the frame record.
//!
//! Matrix, for both verbs: the subject's own call -> none; the actor's own bearer -> none; the delegated token
//! -> `delegated` (native: also `real_actor()` is bob). The guest's actor on the delegated row never equals the
//! subject the same guest reads on the actor's own-bearer row.
//!
//! Run with `RESTACT_REQUIRE_JS=1 cargo test -p restactd --test serial_delegation_native -- adr0109_actor_native::`.

use crate::kill_on_drop::SpawnOwned;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use restactd::{HostBuilder, NativeCtx, NativeVerbSpec, Policy, VerbKind};
use sha2::Sha256;

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

const SECRET: &str = "actor-native-secret-0123456789abcdef";
const NATIVE_ROUTE: &str = "natactor:probe";
const GUEST_ROUTE: &str = "guestactor:probe";

fn builder() -> HostBuilder {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    spec.granted_data = false;
    HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd")).register_native_verb(
        NATIVE_ROUTE,
        spec,
        Arc::new(|ctx: &mut NativeCtx| {
            let one = |a: Option<String>| a.unwrap_or_else(|| "none".to_string());
            Ok(serde_json::to_vec(&serde_json::json!({ "a": one(ctx.actor()), "ra": one(ctx.real_actor()) }))
                .unwrap_or_default())
        }),
    )
}

/// The child half: not a test unless `ACTOR_NATIVE_CHILD=1`.
#[test]
fn host_child() {
    if std::env::var("ACTOR_NATIVE_CHILD").as_deref() != Ok("1") {
        return;
    }
    restactd::run(builder()).expect("host run");
}

fn have_runner() -> bool {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if p.exists() {
        return true;
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm is missing (build it with scripts/build-js-runner.sh)");
    }
    eprintln!("SKIP: js_runner.wasm missing");
    false
}

fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

fn mint(sub: &str) -> String {
    let h = b64(br#"{"alg":"HS256","typ":"JWT"}"#);
    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400;
    let p = b64(format!(r#"{{"sub":"{sub}","exp":{exp}}}"#).as_bytes());
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(format!("{h}.{p}").as_bytes());
    format!("{h}.{p}.{}", b64(&mac.finalize().into_bytes()))
}

type Log = Arc<Mutex<Vec<u8>>>;
fn drain(mut s: impl Read + Send + 'static) -> (Log, std::thread::JoinHandle<()>) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let l2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = s.read(&mut buf) {
            if n == 0 {
                break;
            }
            l2.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    (log, h)
}

fn req(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    write!(s, "{head}\r\n{body}").unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
}

fn json_get(body: &str, key: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body).unwrap()[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} in {body}"))
        .to_string()
}

fn a_native_verbs_actor_is_delegated_and_only_real_actor_names_it() {
    if std::env::var("ACTOR_NATIVE_CHILD").as_deref() == Ok("1") || !have_runner() {
        return;
    }
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "adr0109_actor_native::host_child", "--nocapture", "--test-threads=1"])
        .current_dir(&repo)
        .env("ACTOR_NATIVE_CHILD", "1")
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_JWT_SECRET", SECRET)
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_DELEGATION")
        .env_remove("RESTACT_ISOLATION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn child host");
    let (out, t1) = drain(child.stdout.take().unwrap());
    let (err, t2) = drain(child.stderr.take().unwrap());
    let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    warm.warmed(&String::from_utf8_lossy(&out.lock().unwrap()));

    let u = std::process::id();
    let (alice, bob) = (format!("alice{u}"), format!("bob{u}"));
    let (at, bt) = (mint(&alice), mint(&bob));
    let jh = |t: &str| {
        vec![
            ("Authorization".to_string(), format!("Bearer {t}")),
            ("Content-Type".to_string(), "application/json".to_string()),
        ]
    };
    let call = |m: &str, path: &str, hdr: &[(String, String)], body: &str| -> (u16, String) {
        let h: Vec<(&str, &str)> = hdr.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        req(port, m, path, &h, body)
    };
    // The objects both verbs bind to, and the guest verb.
    for o in ["natactor", "guestactor"] {
        let (s, b) = call(
            "PUT",
            &format!("/act/{o}"),
            &jh(&at),
            r#"{"seed":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#,
        );
        assert!(s == 201 || s == 204 || s == 200, "create {o}: {s} {b}");
    }
    let js = vec![
        ("Authorization".to_string(), format!("Bearer {at}")),
        ("Content-Type".to_string(), "text/javascript".to_string()),
    ];
    let guest = r#"function invoke(i){ return JSON.stringify({s: caller.subject() || "none", a: (typeof caller.actor === "function" ? (caller.actor() || "none") : "NOAPI")}); }"#;
    // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
    let (s, b) = call(
        "POST",
        &format!("/act/modules?verb={GUEST_ROUTE}&lang=text/javascript&wall_ms=30000&kind=action&exec=public"),
        &js,
        guest,
    );
    assert!(s == 200 || s == 201, "deploy guest verb: {s} {b}");

    // A grant alice -> bob, exchanged.
    let (s, g) = call("POST", "/act/tokens/grants", &jh(&at), &format!(r#"{{"actor":"{bob}","read_only":false}}"#));
    assert_eq!(s, 201, "grant: {g}");
    let gid = json_get(&g, "id");
    let form = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange&subject_token={gid}&subject_token_type=urn%3Arestact%3Aparams%3Aoauth%3Atoken-type%3Agrant&actor_token={bt}&actor_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
    );
    let (s, x) =
        req(port, "POST", "/act/tokens/exchange", &[("Content-Type", "application/x-www-form-urlencoded")], &form);
    assert_eq!(s, 200, "exchange: {x}");
    let dt = json_get(&x, "access_token");

    // Rows: (label, token, expected). The guest answers first, so a missing guest
    // binding is named before the native verb is considered.
    let rows: [(&str, &str, String); 3] = [
        ("the subject's own call", at.as_str(), "none".into()),
        ("the actor's OWN bearer", bt.as_str(), "none".into()),
        ("the delegated token", dt.as_str(), bob.clone()),
    ];
    let mut failures = Vec::new();
    // What the guest reads of the actor's own bearer: its pairwise name, which a delegated frame must not report as its actor.
    let (_, own) = call("POST", &format!("/act/{GUEST_ROUTE}"), &jh(bt.as_str()), "{}");
    let bob_as_read = json_get(&own, "s");
    for (label, tok, want) in &rows {
        let (gs, gb) = call("POST", &format!("/act/{GUEST_ROUTE}"), &jh(tok), "{}");
        let (ns, nb) = call("POST", &format!("/act/{NATIVE_ROUTE}"), &jh(tok), "{}");
        if gs != 200 || ns != 200 {
            failures.push(format!("{label}: statuses guest={gs} native={ns} ({gb:?} / {nb:?})"));
            continue;
        }
        // A guest and a native verb both read the fixed string `delegated`; only `real_actor()` names the actor (D9).
        // NOAPI may equal "none" only on the none rows.
        let ga = json_get(&gb, "a");
        let guest_ok = if want == "none" {
            ga == "none" || ga == "NOAPI"
        } else {
            ga == "delegated" && ga != bob_as_read && ga != *want
        };
        if !guest_ok {
            failures.push(format!("{label}: guest caller.actor() = {ga:?}, want none or \"delegated\", never {bob_as_read:?} (what the guest reads of bob) or {want:?}"));
        }
        let want_default = if want == "none" { "none" } else { "delegated" };
        let (na, nra) = (json_get(&nb, "a"), json_get(&nb, "ra"));
        if na != want_default {
            failures.push(format!("{label}: native ctx.actor() = {na:?}, want {want_default:?}"));
        }
        if nra != *want {
            failures.push(format!("{label}: native ctx.real_actor() = {nra:?}, want {want:?}"));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = t1.join();
    let _ = t2.join();
    assert!(failures.is_empty(), "native/guest actor() mismatch:\n{}", failures.join("\n"));
}

#[test]
fn adr0109_actor_native_batch_01() {
    batch!(a_native_verbs_actor_is_delegated_and_only_real_actor_names_it,);
}
