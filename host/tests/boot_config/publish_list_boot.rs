//! `RESTACT_EVENT_PUBLISH_DEFAULT` at boot, and a `publish` list in a seed (ADR-0223 D1, D5, D10): what the effective
//! policy shows, and which values stop the boot. Black-box against the real `restactd` binary, in process and with
//! process isolation. Run with `cargo test -p restactd --test boot_config -- publish_list_boot::`.

use crate::bound_port::wait_for_bound_port;
use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const VAR: &str = "RESTACT_EVENT_PUBLISH_DEFAULT";
const EVENTS_OFF: (&str, &str) = ("RESTACT_DISABLE_EVENTS", "1");
const BOOT_LINE: &str = "REST:ACT host on http://";

type Log = Arc<Mutex<Vec<u8>>>;

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

#[derive(Clone, Copy, Debug)]
enum Backend {
    InProcess,
    Process,
}

const BACKENDS: [Backend; 2] = [Backend::InProcess, Backend::Process];

struct Proc {
    child: KillOnDrop,
    stdout: Log,
    stderr: Log,
    stderr_reader: Option<std::thread::JoinHandle<()>>,
    _data: tempfile::TempDir,
}

/// Start restactd with `env` and no other `RESTACT_*` or `OTEL_*` variable.
fn spawn(backend: Backend, env: &[(&str, &str)]) -> Proc {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for (k, _) in std::env::vars() {
        if k.starts_with("RESTACT_") || k.starts_with("OTEL_") {
            c.env_remove(k);
        }
    }
    let data = private_tempdir::private_tempdir();
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data.path());
    if matches!(backend, Backend::Process) {
        c.env("RESTACT_ISOLATION", "process");
    }
    for (k, v) in env {
        c.env(k, v);
    }
    let mut child =
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_owned().expect("spawn restactd");
    let (stdout, _) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, stderr_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    Proc { child, stdout, stderr, stderr_reader, _data: data }
}

/// The host's stderr when it exits 1 without serving, else what it did instead.
fn refusal(backend: Backend, env: &[(&str, &str)]) -> Result<String, String> {
    let mut p = spawn(backend, env);
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(st) = p.child.try_wait().unwrap() {
            drained::finish(&mut p.stderr_reader, &p.stderr, "stderr");
            let err = text(&p.stderr);
            return if st.code() == Some(1) { Ok(err) } else { Err(format!("exited {:?}: {err}", st.code())) };
        }
        if text(&p.stdout).contains(BOOT_LINE) {
            return Err("booted and served".into());
        }
        assert!(Instant::now() < end, "restactd neither exited nor served in 60s\nstderr: {}", text(&p.stderr));
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs `f` against a serving host, with its port.
fn serving(backend: Backend, env: &[(&str, &str)], f: impl FnOnce(u16)) {
    let mut p = spawn(backend, env);
    let port = wait_for_bound_port(&mut p.child, &p.stdout, &p.stderr, Duration::from_secs(60));
    f(port);
}

fn http(port: u16, method: &str, path: &str, body: &str) -> (u16, Value, String) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        s,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    (status, serde_json::from_str(&body).unwrap_or(Value::Null), body)
}

fn put(port: u16, path: &str, body: Value) -> (u16, String) {
    let (s, _, text) = http(port, "PUT", &format!("/act/{path}"), &body.to_string());
    (s, text)
}

fn meta(port: u16, path: &str, raw: bool) -> Value {
    let uri = format!("/act/{path}?meta=policy{}", if raw { "&raw=1" } else { "" });
    let (s, v, text) = http(port, "GET", &uri, "");
    assert_eq!(s, 200, "control: GET {uri}: {text}");
    v
}

fn report(failures: Vec<String>) {
    assert!(failures.is_empty(), "{} failed:\n  {}", failures.len(), failures.join("\n  "));
}

fn subs(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("sub:u{i}")).collect()
}

// ---- the variable -----------------------------------------------------------------------------------

/// What an object without a list shows, in the effective view only; an object's own list stands.
fn the_effective_view_shows_the_operators_default() {
    let many = subs(64);
    let cases: Vec<(&str, Option<String>, Value)> = vec![
        ("unset", None, json!(["owner", "code:owner"])),
        ("one entry", Some("public".into()), json!(["public"])),
        ("a comma list", Some("owner,code:owner,code:sub:ops".into()), json!(["owner", "code:owner", "code:sub:ops"])),
        ("64 entries", Some(many.join(",")), json!(many)),
        (
            "a JSON array with a comma in a value and an entry object",
            Some(r#"["sub:a,b",{"code":"sub:ops","verb":"rooms/{room}:say"}]"#.into()),
            json!(["sub:a,b", {"code": "sub:ops", "verb": "rooms/{id}:say"}]),
        ),
    ];
    crate::batch::each(&BACKENDS, |b| {
        let mut failures = Vec::new();
        for (case, value, want) in &cases {
            let env: Vec<(&str, &str)> = value.iter().map(|v| (VAR, v.as_str())).collect();
            serving(b, &env, |port| {
                for (path, body) in [("t/bare", json!({"k": "v"})), ("t/own", json!({"$policy": {"read": ["public"]}}))]
                {
                    let (s, text) = put(port, path, body);
                    assert_eq!(s, 201, "control: PUT {path}: {text}");
                    let effective = meta(port, path, false);
                    if effective["publish"] != *want {
                        failures.push(format!("{case}: {path} shows {}", effective["publish"]));
                    }
                    if let Some(p) = meta(port, path, true).get("publish") {
                        failures.push(format!("{case}: the raw view of {path} shows {p}"));
                    }
                }
                let (s, text) = put(port, "t/listed", json!({"$policy": {"read": ["public"], "publish": ["sub:zoe"]}}));
                if s != 201 {
                    failures.push(format!("{case}: an object's own list answered {s} {text}"));
                } else if meta(port, "t/listed", false)["publish"] != json!(["sub:zoe"]) {
                    failures.push(format!("{case}: the default replaced an object's own list"));
                }
            });
        }
        report(failures);
    });
}

fn a_malformed_default_stops_the_boot_and_names_the_variable() {
    let (commas, array) = (subs(65).join(","), json!(subs(65)).to_string());
    let long = format!("sub:{}", "a".repeat(509));
    let bad: Vec<(&str, &str)> = vec![
        ("an empty value", ""),
        ("an empty list", "[]"),
        ("code: without an author", "code:"),
        ("an unknown matcher", "owner,everybody"),
        ("an empty entry", "owner,,public"),
        ("broken JSON", r#"["owner""#),
        ("a bare route", "rooms/{id}:say"),
        ("code alone in an entry object", r#"[{"code":"owner"}]"#),
        ("65 entries", &commas),
        ("65 entries in a JSON array", &array),
        ("an entry of 513 bytes", &long),
    ];
    crate::batch::each(&BACKENDS, |b| {
        serving(b, &[(VAR, "owner")], |_| {});
        let mut failures = Vec::new();
        for (case, value) in &bad {
            // The value is read the same way with eventing off, so one case shows that it is read at all.
            for events_off in if *case == "an unknown matcher" { &[false, true][..] } else { &[false][..] } {
                let events_off = *events_off;
                let mut env = vec![(VAR, *value)];
                if events_off {
                    env.push(EVENTS_OFF);
                }
                match refusal(b, &env) {
                    Ok(err) if err.lines().any(|l| l.contains(VAR)) => {}
                    Ok(err) => failures.push(format!("{case}, events off {events_off}: no line names {VAR}: {err}")),
                    Err(did) => failures.push(format!("{case}, events off {events_off}: {did}")),
                }
            }
        }
        report(failures);
    });
}

fn with_eventing_disabled_the_effective_view_leaves_the_default_out() {
    crate::batch::each(&BACKENDS, |b| {
        serving(b, &[(VAR, "public"), EVENTS_OFF], |port| {
            let (s, text) = put(port, "t/bare", json!({"k": "v"}));
            assert_eq!(s, 201, "control: PUT: {text}");
            let effective = meta(port, "t/bare", false);
            assert!(effective["read"].is_array(), "control: the view shows the other lists: {effective}");
            assert!(effective.get("publish").is_none(), "the effective view shows {}", effective["publish"]);
        });
    });
}

// ---- seeds ------------------------------------------------------------------------------------------

fn bundle(policy: &Value) -> tempfile::TempDir {
    let d = private_tempdir::private_tempdir();
    let entry = json!({"object": "rooms/lobby", "members": {"k": "v", "$policy": policy}});
    std::fs::write(d.path().join("restact-seed.json"), json!({"restact_seed": 1, "entries": [entry]}).to_string())
        .unwrap();
    d
}

fn a_seeded_publish_list_comes_back_as_written() {
    let list = json!([
        "public",
        "owner",
        "sub:ops",
        "role:editor",
        "group:team",
        "scope:rooms",
        "claim:team=red",
        "prop:speaker",
        "code:owner",
        "code:sub:ops",
        {"code": "owner", "verb": "rooms/{id}:say"},
        {"code": "sub:ops", "principal": "group:team"},
        {"code": "sub:ops", "verb": "rooms/{id}:say", "principal": "owner"},
    ]);
    crate::batch::each(&BACKENDS, |b| {
        let plain = bundle(&json!({"read": ["public"]}));
        serving(b, &[("RESTACT_SEED_DIRS", plain.path().to_str().unwrap())], |port| {
            assert_eq!(meta(port, "rooms/lobby", true)["read"], json!(["public"]), "control: a seed without a list");
        });
        let d = bundle(&json!({"read": ["public"], "publish": list}));
        serving(b, &[("RESTACT_SEED_DIRS", d.path().to_str().unwrap())], |port| {
            for raw in [true, false] {
                assert_eq!(meta(port, "rooms/lobby", raw)["publish"], list, "raw={raw}");
            }
        });
    });
}

fn a_seed_with_a_malformed_publish_list_stops_the_boot() {
    let publish = |p: Value| json!({"read": ["public"], "publish": p});
    let bad = [
        ("an empty list", publish(json!([])), true),
        ("65 entries", publish(json!(subs(65))), true),
        ("an unknown matcher", publish(json!(["everybody"])), true),
        ("a bare route", publish(json!(["rooms/{id}:say"])), true),
        ("code alone", publish(json!([{"code": "owner"}])), true),
        ("a string for the list", publish(json!("owner")), true),
        ("code:owner in read", json!({"read": ["code:owner"]}), false),
    ];
    crate::batch::each(&BACKENDS, |b| {
        let plain = bundle(&json!({"read": ["public"]}));
        serving(b, &[("RESTACT_SEED_DIRS", plain.path().to_str().unwrap())], |_| {});
        let mut failures = Vec::new();
        for (case, policy, names_list) in &bad {
            let d = bundle(policy);
            match refusal(b, &[("RESTACT_SEED_DIRS", d.path().to_str().unwrap())]) {
                // A host that does not know the list refuses it as an unknown member, which is not this rule.
                Ok(err) if *names_list && (!err.contains("publish") || err.contains("unknown member")) => {
                    failures.push(format!("{case}: the refusal is not about the list: {err}"));
                }
                Ok(_) => {}
                Err(did) => failures.push(format!("{case}: {did}")),
            }
        }
        report(failures);
    });
}

#[test]
fn publish_default_boot_batch() {
    batch!(
        the_effective_view_shows_the_operators_default,
        a_malformed_default_stops_the_boot_and_names_the_variable,
        with_eventing_disabled_the_effective_view_leaves_the_default_out,
    );
}

#[test]
fn publish_seed_boot_batch() {
    batch!(a_seeded_publish_list_comes_back_as_written, a_seed_with_a_malformed_publish_list_stops_the_boot);
}
