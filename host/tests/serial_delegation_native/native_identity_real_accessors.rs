//! ADR-0173 D9 -- the `real_*` accessors, `subject_kind` and `set_subject` of `NativeCtx`: the real identity
//! stays available to server code under names that say so, while the default accessors answer the pairwise
//! name a guest in the same frame reads.
//!
//! Like `adr0109_actor_native.rs`, the test re-executes ITSELF as the embedding host (a native verb needs a
//! `HostBuilder`). **Pinned API (the implementer follows it; escalate, do not weaken):**
//! `real_subject()`, `real_claim(name)`, `real_actor()` -> `Option<String>`, `real_invoker()` -> `Result<Option<String>,
//! InvocationError>` (ADR-0084),
//! `real_principal() -> &Principal`, `subject_kind() -> restactd::SubjectForm`, `subject() -> Result<Option<String>,
//! InvocationError>`, `set_subject(name)` -> `Result<(), InvocationError>`.
//!
//! Run with `cargo test -p restactd --test serial_delegation_native -- native_identity_real_accessors::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use restactd::{HostBuilder, NativeCtx, NativeVerbSpec, Policy, SubjectForm, VerbKind};
use sha2::Sha256;

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

const SECRET: &str = "real-accessors-secret-0123456789abcdef";
const CHILD: &str = "REAL_ACCESSORS_CHILD";

fn builder() -> HostBuilder {
    let mut who = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    who.granted_data = false;
    who.invoker_grant = true;
    let mut set = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    set.granted_data = true;
    let mut set_at = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    set_at.granted_data = true;
    HostBuilder::new()
        .compile_child_exe(env!("CARGO_BIN_EXE_restactd"))
        .register_native_verb(
            "natreal:who",
            who,
            Arc::new(|ctx: &mut NativeCtx| {
                let one = |a: Option<String>| a.map(serde_json::Value::from).unwrap_or(serde_json::Value::Null);
                let kind = if matches!(ctx.subject_kind(), SubjectForm::Pairwise) { "pairwise" } else { "real" };
                let v = serde_json::json!({
                    "s": one(ctx.subject()?), "i": one(ctx.invoker()?), "rs": one(ctx.real_subject()), "ri": one(ctx.real_invoker()?),
                    "rc": one(ctx.real_claim("dept")), "rp": one(ctx.real_principal().subject.clone()), "k": kind,
                });
                Ok(serde_json::to_vec(&v).unwrap_or_default())
            }),
        )
        .register_native_verb(
            "natset/{id}:name",
            set,
            Arc::new(|ctx: &mut NativeCtx| {
                ctx.set_subject("owner_ref")?;
                Ok(b"ok".to_vec())
            }),
        )
        .register_native_verb(
            "natsetat:name",
            set_at,
            Arc::new(|ctx: &mut NativeCtx| {
                ctx.set_subject_at("natset/atx", "owner_ref")?;
                Ok(b"ok".to_vec())
            }),
        )
}

/// The child half: not a test unless `REAL_ACCESSORS_CHILD=1`.
#[test]
fn host_child() {
    if std::env::var(CHILD).as_deref() != Ok("1") {
        return;
    }
    restactd::run(builder()).expect("host run");
}

fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

fn mint(sub: &str) -> String {
    mint_with(sub, "eng")
}

fn mint_with(sub: &str, dept: &str) -> String {
    mint_claims(sub, dept, "")
}

/// A token carrying the consent scope (ADR-0181: only the caller's own credential may name them).
fn mint_consenting(sub: &str) -> String {
    mint_claims(sub, "eng", "identity:disclose")
}

fn mint_claims(sub: &str, dept: &str, scope: &str) -> String {
    let h = b64(br#"{"alg":"HS256","typ":"JWT"}"#);
    let exp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 86_400;
    let p = b64(format!(r#"{{"sub":"{sub}","dept":"{dept}","scope":"{scope}","exp":{exp}}}"#).as_bytes());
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

fn spawn_child() -> (KillOnDrop, Log, Log, u16, Vec<std::thread::JoinHandle<()>>) {
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "native_identity_real_accessors::host_child", "--nocapture", "--test-threads=1"])
        .current_dir(&repo)
        .env(CHILD, "1")
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_JWT_SECRET", SECRET)
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_DELEGATION")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_IDENTITY_DISCLOSE_REAL")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn child host");
    let (out, t1) = drain(child.stdout.take().unwrap());
    let (err, t2) = drain(child.stderr.take().unwrap());
    let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    warm.warmed(&String::from_utf8_lossy(&out.lock().unwrap()));
    (child, out, err, port, vec![t1, t2])
}

fn hdr(t: &str) -> Vec<(String, String)> {
    vec![
        ("Authorization".to_string(), format!("Bearer {t}")),
        ("Content-Type".to_string(), "application/json".to_string()),
    ]
}

fn call(port: u16, m: &str, path: &str, t: Option<&str>, body: &str) -> (u16, String) {
    let h = t.map(hdr).unwrap_or_else(|| vec![("Content-Type".to_string(), "application/json".to_string())]);
    let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    req(port, m, path, &h, body)
}

fn field(v: &serde_json::Value, k: &str) -> Option<String> {
    v[k].as_str().map(String::from)
}

fn the_real_accessors_answer_the_real_identity_and_the_defaults_do_not() {
    if std::env::var(CHILD).as_deref() == Ok("1") {
        return;
    }
    let (mut child, _out, _err, port, threads) = spawn_child();
    let u = std::process::id();
    let (alice, bob) = (format!("alice{u}"), format!("bob{u}"));
    let (at, bt) = (mint(&alice), mint(&bob));

    let (s, b) = call(port, "POST", "/act/natreal:who", Some(&at), "{}");
    assert_eq!(s, 200, "natreal:who as alice: {b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    // The real accessors answer the real identity.
    assert_eq!(field(&v, "rs").as_deref(), Some(alice.as_str()), "real_subject(): {b}");
    assert_eq!(field(&v, "ri").as_deref(), Some(alice.as_str()), "real_invoker() with the grant: {b}");
    assert_eq!(field(&v, "rc").as_deref(), Some("eng"), "real_claim(\"dept\"): {b}");
    assert_eq!(field(&v, "rp").as_deref(), Some(alice.as_str()), "real_principal().subject: {b}");
    // The default accessors answer a pairwise name over the verb's owner, never the real one, and say so.
    let s_def = field(&v, "s").unwrap_or_default();
    assert_eq!(s_def.len(), 43, "subject() is a 43-character pairwise name: {b}");
    assert_ne!(s_def, alice, "subject() is not the real subject: {b}");
    assert_eq!(field(&v, "k").as_deref(), Some("pairwise"), "subject_kind(): {b}");
    assert_eq!(field(&v, "i"), field(&v, "s"), "an unswitched frame's invoker equals its subject: {b}");
    // Control: another caller gets another pairwise name and its own real one.
    let (s2, b2) = call(port, "POST", "/act/natreal:who", Some(&bt), "{}");
    assert_eq!(s2, 200, "natreal:who as bob: {b2}");
    let v2: serde_json::Value = serde_json::from_str(&b2).unwrap();
    assert_eq!(field(&v2, "rs").as_deref(), Some(bob.as_str()), "real_subject() follows the caller: {b2}");
    assert_ne!(field(&v2, "s"), field(&v, "s"), "two callers, two pairwise names: {b2}");
    // Anonymous: no real subject either.
    let (s3, b3) = call(port, "POST", "/act/natreal:who", None, "{}");
    assert_eq!(s3, 200, "natreal:who anonymous: {b3}");
    let v3: serde_json::Value = serde_json::from_str(&b3).unwrap();
    assert!(v3["rs"].is_null() && v3["ri"].is_null() && v3["s"].is_null(), "anonymous reads none everywhere: {b3}");

    let _ = child.kill();
    let _ = child.wait();
    for t in threads {
        let _ = t.join();
    }
}

fn set_subject_names_the_caller_for_a_prop_matcher() {
    if std::env::var(CHILD).as_deref() == Ok("1") {
        return;
    }
    let (mut child, _out, _err, port, threads) = spawn_child();
    let u = std::process::id();
    let (alice, bob, carol) = (format!("alice{u}"), format!("bob{u}"), format!("carol{u}"));
    let (at, bt, ct) = (mint(&alice), mint_consenting(&bob), mint(&carol));
    let obj = "/act/natset/x";
    let (s, b) = call(
        port,
        "PUT",
        obj,
        Some(&at),
        r#"{"seed":"1","$policy":{"read":["owner","prop:owner_ref"],"write":["public"],"delete":["owner"]}}"#,
    );
    assert!(s == 200 || s == 201 || s == 204, "create: {s} {b}");
    // Control: bob is not admitted before the property names him.
    assert_ne!(call(port, "GET", obj, Some(&bt), "").0, 200, "control: bob does not read before owner_ref names him");
    let (s, b) = call(port, "POST", "/act/natset/x:name", Some(&bt), "{}");
    assert_eq!(s, 200, "bob runs natset/x:name: {b}");
    assert_eq!(
        call(port, "GET", obj, Some(&bt), "").0,
        200,
        "prop:owner_ref now admits bob (the real subject is stored)"
    );
    assert_ne!(
        call(port, "GET", obj, Some(&ct), "").0,
        200,
        "control: carol, whom owner_ref does not name, stays refused"
    );
    // Anonymous has no subject to name: refused as `set` of that value would be (ADR-0173 D7).
    let (s, b) = call(port, "POST", "/act/natset/x:name", None, "{}");
    assert_eq!(s, 403, "anonymous set_subject is forbidden: {b}");
    assert!(b.contains("no subject to write"), "anonymous is refused for having no subject, not for consent: {b}");

    let _ = child.kill();
    let _ = child.wait();
    for t in threads {
        let _ = t.join();
    }
}

fn set_subject_without_the_consent_scope_is_refused_and_stores_nothing() {
    if std::env::var(CHILD).as_deref() == Ok("1") {
        return;
    }
    let (mut child, _out, _err, port, threads) = spawn_child();
    let u = std::process::id();
    let (alice, carol) = (format!("alice{u}"), format!("carol{u}"));
    let (at, ct) = (mint(&alice), mint(&carol));
    let policy = r#"{"seed":"1","$policy":{"read":["owner","prop:owner_ref"],"write":["public"],"delete":["owner"]}}"#;
    for (path, verb) in [("/act/natset/c", "/act/natset/c:name"), ("/act/natset/atx", "/act/natsetat:name")] {
        let (s, b) = call(port, "PUT", path, Some(&at), policy);
        assert!(s == 200 || s == 201 || s == 204, "create {path}: {s} {b}");
        let (s, b) = call(port, "POST", verb, Some(&ct), "{}");
        assert_eq!(s, 403, "{verb} without identity:disclose must be refused: {b}");
        assert!(b.contains("identity:disclose"), "the refusal names the consent scope: {b}");
        assert_ne!(
            call(port, "GET", path, Some(&ct), "").0,
            200,
            "nothing stored: carol is still not admitted on {path}"
        );
        let (s, b) = call(port, "GET", path, Some(&at), "");
        assert_eq!(s, 200, "owner reads {path}: {b}");
        assert!(!b.contains("owner_ref"), "no owner_ref was written on {path}: {b}");
    }

    let _ = child.kill();
    let _ = child.wait();
    for t in threads {
        let _ = t.join();
    }
}

#[test]
fn native_identity_real_accessors_batch_01() {
    batch!(the_real_accessors_answer_the_real_identity_and_the_defaults_do_not,);
}

#[test]
fn native_identity_real_accessors_batch_02() {
    batch!(
        set_subject_names_the_caller_for_a_prop_matcher,
        set_subject_without_the_consent_scope_is_refused_and_stores_nothing,
    );
}
