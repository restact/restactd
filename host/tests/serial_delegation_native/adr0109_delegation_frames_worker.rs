//! ADR-0109 D6 a / D9 / D10 -- the delegation record over the WORKER WIRE.
//! The real `restactd` binary over one fs data dir, run twice: in-process (the
//! control) and under `RESTACT_ISOLATION=process`, where frames execute in a re-exec'd
//! worker that has no request, no grant and no `Principal` field to carry the record --
//! only what `process_exec.rs` puts on the wire (`host/src/lib.rs` ~L2350-2361 notes it
//! carries no `sub_scope` today).
//!
//! Scenario (all over HTTP; the facet and a hook-recorded event payload are the
//! observers, because `identity.actor()` is covered by `adr0109_actor_native.rs`):
//! 1. alice owns `tgt` and a public action `act` that writes it; a hook on `tgt`
//!    records the event payload it receives in `mark`;
//! 2. CONTROL: alice's own `act` call -> provenance `updated` is `{subject: alice}` and
//!    the hook's payload has no `actor`;
//! 3. alice grants bob; bob exchanges; the delegated `act` call -> the write inside the
//!    frame records `actor = bob` in BOTH the facet and the event payload;
//! 4. STAMP: bob (delegated) deploys an elevated `runs_as=owner exec=public` writer;
//!    bob's OWN bearer invokes it -> the facet says `actor = bob` (the stamp's actor
//!    crossed the wire, not the invoker's);
//! 5. no grant id appears in the facet.
//!
//! Run with `RESTACT_REQUIRE_JS=1 cargo test -p restactd --test serial_delegation_native -- adr0109_delegation_frames_worker::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::bound_port;
use crate::shared_compile_cache;
use bound_port::wait_for_bound_port;

type Log = Arc<Mutex<Vec<u8>>>;
const SECRET: &str = "nosign-pin-secret-0123456789abcdef";
fn writer(target: &str) -> String {
    format!(
        r#"function invoke(i){{ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); obj.setAt("{target}","k",String(n)); return String(n); }}"#
    )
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

struct Host {
    child: KillOnDrop,
    port: u16,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Host {
    fn boot(data: &std::path::Path, with_secret: bool, process: bool) -> Host {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
        cmd.current_dir(repo)
            .env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", data)
            .env_remove("RESTACT_DATABASE_URL")
            .env_remove("RESTACT_DELEGATION")
            .env_remove("RESTACT_JWT_SECRET")
            .env_remove("RESTACT_ISOLATION");
        if with_secret {
            cmd.env("RESTACT_JWT_SECRET", SECRET);
        }
        if process {
            cmd.env("RESTACT_ISOLATION", "process");
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
        let mut child = cmd.spawn_owned().expect("spawn");
        let (out, t1) = drain(child.stdout.take().unwrap());
        let (err, t2) = drain(child.stderr.take().unwrap());
        let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(60));
        warm.warmed(&String::from_utf8_lossy(&out.lock().unwrap()));
        Host { child, port, threads: vec![t1, t2] }
    }

    fn req(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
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

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn json_get(body: &str, key: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body).unwrap()[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} in {body}"))
        .to_string()
}

fn run(process: bool) {
    if !have_runner() {
        return;
    }
    let data = private_tempdir::private_tempdir();
    let u = std::process::id();
    let (alice, bob) = (format!("alice{u}"), format!("bob{u}"));
    let (at, bt) = (mint(&alice), mint(&bob));
    let (tgt, act, mark, st) = (format!("tgt{u}"), format!("act{u}"), format!("mark{u}"), format!("st{u}"));
    let tag = format!("process={process}");
    let host = Host::boot(data.path(), true, process);
    let jh = |t: &str| {
        vec![
            ("Authorization".to_string(), format!("Bearer {t}")),
            ("Content-Type".to_string(), "application/json".to_string()),
        ]
    };
    let call = |m: &str, path: &str, hdr: &[(String, String)], body: &str| -> (u16, String) {
        let h: Vec<(&str, &str)> = hdr.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        host.req(m, path, &h, body)
    };
    let js = |t: &str| {
        vec![
            ("Authorization".to_string(), format!("Bearer {t}")),
            ("Content-Type".to_string(), "text/javascript".to_string()),
        ]
    };
    for o in [&tgt, &act, &mark, &st] {
        let (s, b) = call(
            "PUT",
            &format!("/act/{o}"),
            &jh(&at),
            r#"{"seed":"1","$policy":{"read":["public"],"write":["owner"],"delete":["owner"]}}"#,
        );
        assert!(s == 201 || s == 204 || s == 200, "create {o}: {s} {b}");
    }
    // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
    let (s, b) = call(
        "POST",
        &format!("/act/modules?verb={act}:run&lang=text/javascript&wall_ms=30000&kind=action&exec=public"),
        &js(&at),
        &writer(&tgt),
    );
    assert!(s == 200 || s == 201, "deploy act: {s} {b}");
    let hook = format!(r#"function invoke(i){{ obj.setAt("{mark}","ev",String(i)); return "ok"; }}"#);
    // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
    let (s, b) = call(
        "POST",
        &format!("/act/modules?verb={tgt}:onChange&lang=text/javascript&wall_ms=30000&kind=action"),
        &js(&at),
        &hook,
    );
    assert!(s == 200 || s == 201, "deploy hook: {s} {b}");
    let prov = |obj: &str| -> serde_json::Value {
        let (s, b) = call("GET", &format!("/act/{obj}?meta=provenance"), &jh(&at), "");
        assert_eq!(s, 200, "[{tag}] GET ?meta=provenance on {obj}: {b}");
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert!(!b.contains("grant"), "[{tag}] the facet names a grant: {b}");
        v
    };
    let ev_of = || -> String { call("GET", &format!("/act/{mark}"), &jh(&at), "").1 };

    // 2. control: alice's own call.
    let (s, b) = call("POST", &format!("/act/{act}:run"), &jh(&at), "{}");
    assert_eq!(s, 200, "[{tag}] control call: {b}");
    let ev = ev_of();
    assert!(
        ev.contains(&alice) && !ev.contains("actor"),
        "[{tag}] control: hook payload has subject alice and no actor: {ev}"
    );
    let p = prov(&tgt);
    assert_eq!(p["updated"]["subject"], alice.as_str(), "[{tag}] control: {p}");
    assert!(p["updated"].get("actor").is_none(), "[{tag}] control: no actor: {p}");

    // 3. delegated call.
    let (s, g) = call("POST", "/act/tokens/grants", &jh(&at), &format!(r#"{{"actor":"{bob}","read_only":false}}"#));
    assert_eq!(s, 201, "grant: {g}");
    let gid = json_get(&g, "id");
    let form = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange&subject_token={gid}&subject_token_type=urn%3Arestact%3Aparams%3Aoauth%3Atoken-type%3Agrant&actor_token={bt}&actor_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
    );
    let (s, x) =
        host.req("POST", "/act/tokens/exchange", &[("Content-Type", "application/x-www-form-urlencoded")], &form);
    assert_eq!(s, 200, "exchange: {x}");
    let dt = json_get(&x, "access_token");
    let (s, b) = call("POST", &format!("/act/{act}:run"), &jh(&dt), "{}");
    assert_eq!(s, 200, "[{tag}] delegated call: {b}");
    let p = prov(&tgt);
    assert_eq!(p["updated"]["subject"], alice.as_str(), "[{tag}] {p}");
    assert_eq!(p["updated"]["actor"], bob.as_str(), "[{tag}] the write inside the frame records the actor: {p}");
    assert!(!p.to_string().contains(&gid), "[{tag}] grant id in the facet: {p}");
    let ev = ev_of();
    assert!(ev.contains("actor") && ev.contains(&bob), "[{tag}] the hook's event payload carries the actor: {ev}");

    // 4. the stamp: bob deploys an elevated writer under delegation; bob's OWN bearer runs it.
    // restact#342: not a timing test; the 2 s default 504s on a loaded runner.
    let (s, b) = call(
        "POST",
        &format!("/act/modules?verb={st}:run&lang=text/javascript&wall_ms=30000&kind=action&runs_as=owner&exec=public"),
        &js(&dt),
        &writer(&tgt),
    );
    assert!(s == 200 || s == 201, "[{tag}] delegated elevated deploy: {s} {b}");
    let (s, b) = call("POST", &format!("/act/{st}:run"), &jh(&bt), "{}");
    assert_eq!(s, 200, "[{tag}] bob's own invoke of the stamped verb: {b}");
    let p = prov(&tgt);
    assert_eq!(p["updated"]["subject"], alice.as_str(), "[{tag}] the stamped frame runs as its owner: {p}");
    assert_eq!(p["updated"]["actor"], bob.as_str(), "[{tag}] the stamp's actor crossed the wire: {p}");
    host.stop();
}

fn delegation_record_rides_the_frame_in_process() {
    run(false);
}

fn delegation_record_rides_the_frame_under_process_isolation() {
    run(true);
}

#[test]
fn adr0109_delegation_frames_worker_batch_01() {
    batch!(delegation_record_rides_the_frame_in_process, delegation_record_rides_the_frame_under_process_isolation,);
}
