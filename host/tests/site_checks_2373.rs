//! An embedder's site checks at process level (ADR-0221 D2): an invalid list stops the real host with one line
//! before it binds, a worker that holds registrations runs no guest code, and without them neither backend changes.
//!
//! The target has its own `main` (`harness = false`), see `support/native_driver.rs`.
//!
//! Run with `cargo test -p restactd --test site_checks_2373`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use restactd::site_checks::{Hook, Preparation, PrepareCall, Scope, SiteResult, Skip};
use restactd::{HostBuilder, NativeCtx, NativeVerbSpec, Policy, VerbKind};

#[path = "support/bound_port.rs"]
mod bound_port;
#[path = "common/kill_on_drop.rs"]
mod kill_on_drop;
#[path = "support/native_driver.rs"]
mod native_driver;
#[path = "common/private_tempdir.rs"]
mod private_tempdir;

use kill_on_drop::{KillOnDrop, SpawnOwned};

const CHILD: &str = "SITE_CHECKS_CHILD";
/// Which list the host child registers. Not on the worker's environment allowlist.
const CASE: &str = "SITE_CHECKS_CASE";
/// Where the native writes its marker. The one variable on the worker's allowlist that this embedder leaves
/// unread otherwise, so the directory reaches a worker too.
const MARK_DIR: &str = "RESTACT_DEMO_NATIVE";
/// In the marker directory: the worker registers a check. The host child never reads it.
const IN_WORKER: &str = "register-in-worker";

const EVENTS_OFF: &[(&str, &str)] = &[("RESTACT_DISABLE_EVENTS", "1")];
const HTTP_OFF: &[(&str, &str)] = &[("RESTACT_VERB_HTTP_HANDLERS", "off")];

enum Cell {
    Boots {
        env: &'static [(&'static str, &'static str)],
    },
    /// The refusal line must hold every one of `says`, compared without case.
    Refuses {
        isolated: bool,
        says: &'static [&'static str],
    },
    HeldPortStopsAValidHost,
    Call {
        isolated: bool,
        worker_registers: bool,
    },
    Judged,
    /// A served read whose check outlasts the 2,000 ms a read has without the site's extra time.
    SlowRead,
    /// A stored object is judged on the read, over each store.
    JudgedObject {
        store: Backing,
    },
    /// The values of a listed object are judged, over each store.
    JudgedListing {
        store: Backing,
    },
}

#[derive(Clone, Copy)]
enum Backing {
    Memory,
    File,
    Postgres,
}

/// Each cell's name, the list its host registers, and what it asserts.
const CELLS: [(&str, &str, Cell); 30] = [
    ("the_server_hands_its_checks_to_the_engine", "refusing", Cell::Judged),
    ("a_valid_registration_boots", "valid", Cell::Boots { env: &[] }),
    ("events_off_needs_no_events_skip", "no_events_skip", Cell::Boots { env: EVENTS_OFF }),
    ("http_verbs_off_needs_no_responses_skip", "no_responses_skip", Cell::Boots { env: HTTP_OFF }),
    ("a_held_port_stops_a_valid_host", "valid", Cell::HeldPortStopsAValidHost),
    ("a_check_time_of_zero_boots", "time_zero", Cell::Boots { env: &[] }),
    ("a_check_time_of_30000_boots", "time_max", Cell::Boots { env: &[] }),
    ("a_check_time_without_registrations_boots", "time_alone", Cell::Boots { env: &[] }),
    (
        "a_check_time_over_30000_refuses_boot",
        "time_over",
        Cell::Refuses { isolated: false, says: &["site_check_time_ms", "0 to 30000"] },
    ),
    (
        "a_check_time_over_30000_refuses_boot_without_registrations",
        "time_over_alone",
        Cell::Refuses { isolated: false, says: &["site_check_time_ms", "0 to 30000"] },
    ),
    ("a_stored_read_has_the_sites_extra_time", "slow_objects", Cell::SlowRead),
    ("a_pattern_scope_refuses_boot", "pattern", Cell::Refuses { isolated: false, says: &["zq-entry/{id}"] }),
    (
        "a_scope_with_a_newline_refuses_boot_in_one_line",
        "newline",
        Cell::Refuses { isolated: false, says: &["zq-entry"] },
    ),
    ("a_bad_revision_refuses_boot", "revision", Cell::Refuses { isolated: false, says: &["zq-entry"] }),
    ("a_second_preparation_refuses_boot", "twice", Cell::Refuses { isolated: false, says: &["zq-entry"] }),
    ("a_preparation_on_get_boots", "on_get", Cell::Boots { env: &[] }),
    ("too_many_registrations_refuse_boot", "too_many", Cell::Refuses { isolated: false, says: &["256"] }),
    (
        "an_unskipped_events_kind_refuses_boot",
        "no_events_skip",
        Cell::Refuses { isolated: false, says: &["zq-entry", "events"] },
    ),
    (
        "an_unskipped_responses_kind_refuses_boot",
        "no_responses_skip",
        Cell::Refuses { isolated: false, says: &["zq-entry", "responses"] },
    ),
    (
        "process_isolation_with_a_check_refuses_boot",
        "valid_check",
        Cell::Refuses { isolated: true, says: &["isolation"] },
    ),
    (
        "process_isolation_with_a_preparation_refuses_boot",
        "valid_prepare",
        Cell::Refuses { isolated: true, says: &["isolation"] },
    ),
    ("a_worker_with_registrations_runs_no_verb", "none", Cell::Call { isolated: true, worker_registers: true }),
    (
        "no_registration_leaves_the_in_process_backend_alone",
        "none",
        Cell::Call { isolated: false, worker_registers: false },
    ),
    ("no_registration_leaves_process_isolation_alone", "none", Cell::Call { isolated: true, worker_registers: false }),
    ("a_stored_read_is_judged_in_memory", "objects", Cell::JudgedObject { store: Backing::Memory }),
    ("a_stored_read_is_judged_on_the_file_store", "objects", Cell::JudgedObject { store: Backing::File }),
    ("a_stored_read_is_judged_on_postgresql", "objects", Cell::JudgedObject { store: Backing::Postgres }),
    ("a_listing_is_judged_in_memory", "listings", Cell::JudgedListing { store: Backing::Memory }),
    ("a_listing_is_judged_on_the_file_store", "listings", Cell::JudgedListing { store: Backing::File }),
    ("a_listing_is_judged_on_postgresql", "listings", Cell::JudgedListing { store: Backing::Postgres }),
];

fn accept(_: &SiteResult<'_>) -> bool {
    true
}

fn reject(_: &SiteResult<'_>) -> bool {
    false
}

/// Longer than a stored read's own time.
const SLOW: Duration = Duration::from_millis(3_000);

fn slow_accept(_: &SiteResult<'_>) -> bool {
    std::thread::sleep(SLOW);
    true
}

fn refuse(_: &mut PrepareCall<'_>) -> Option<Preparation> {
    None
}

/// A check naming every kind it may leave out, except `but`.
fn check(b: HostBuilder, scope: Scope, revision: &str, but: Option<Skip>) -> HostBuilder {
    let all = [Skip::Objects, Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events];
    b.register_site_check(scope, revision, Hook::new(accept).skip(all.into_iter().filter(|k| Some(*k) != but)))
}

fn register(b: HostBuilder, case: &str) -> HostBuilder {
    match case {
        "none" => b,
        "time_zero" => check(b.site_check_time_ms(0), Scope::under("/"), "v1", None),
        "time_max" => check(b.site_check_time_ms(30_000), Scope::under("/"), "v1", None),
        "time_alone" => b.site_check_time_ms(5_000),
        "time_over" => check(b.site_check_time_ms(30_001), Scope::under("/"), "v1", None),
        "time_over_alone" => b.site_check_time_ms(30_001),
        "valid" => check(check(b, Scope::under("/"), "v1", None), Scope::route("club:pick"), "v2", None)
            .register_site_prepare("club:pick", "v3", refuse),
        "refusing" => b.register_site_check(
            Scope::route("sc:read"),
            "v1",
            Hook::new(reject).skip([Skip::Objects, Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events]),
        ),
        "objects" => b.register_site_check(
            Scope::under("zq-obj"),
            "v1",
            Hook::new(reject).skip([Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events]),
        ),
        "slow_objects" => b.site_check_time_ms(5_000).register_site_check(
            Scope::under("zq-obj"),
            "v1",
            Hook::new(slow_accept).skip([Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events]),
        ),
        "listings" => b.register_site_check(
            Scope::under("zq-obj"),
            "v1",
            Hook::new(reject).skip([Skip::Objects, Skip::Responses, Skip::Actions, Skip::Events]),
        ),
        "valid_check" => check(b, Scope::route("zq-entry:pick"), "v1", None),
        "valid_prepare" => b.register_site_prepare("zq-entry:pick", "v1", refuse),
        "pattern" => check(b, Scope::under("zq-entry/{id}"), "v1", None),
        "newline" => check(b, Scope::under("zq-entry\nfatal: forged"), "v1", None),
        "revision" => check(b, Scope::under("zq-entry"), "two words", None),
        "twice" => b.register_site_prepare("zq-entry:pick", "v1", refuse).register_site_prepare(
            "/zq-entry/:pick",
            "v2",
            refuse,
        ),
        "on_get" => b.register_site_prepare("zq-entry:get", "v1", refuse),
        "too_many" => (0..257).fold(b, |b, i| check(b, Scope::under("zq-entry"), &format!("v{i}"), None)),
        "no_events_skip" => check(b, Scope::under("zq-entry"), "v1", Some(Skip::Events)),
        "no_responses_skip" => check(b, Scope::under("zq-entry"), "v1", Some(Skip::Responses)),
        other => panic!("unknown case {other}"),
    }
}

/// Whether this process is an isolation worker: only a worker carries the re-exec marker.
fn worker_note() -> String {
    format!("worker={}", std::env::var_os("RESTACT_WORKER").is_some())
}

fn builder() -> HostBuilder {
    let b = HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd")).register_native_verb(
        "sc:mark",
        NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous")),
        Arc::new(|_ctx: &mut NativeCtx| {
            if let Some(dir) = std::env::var_os(MARK_DIR) {
                std::fs::write(Path::new(&dir).join("ran"), b"ran").expect("write the marker");
            }
            Ok(worker_note().into_bytes())
        }),
    );
    let b = b.register_native_verb(
        "sc:read",
        NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous")),
        Arc::new(|_ctx: &mut NativeCtx| Ok(b"read".to_vec())),
    );
    if std::env::var_os("RESTACT_WORKER").is_none() {
        return register(b, std::env::var(CASE).as_deref().unwrap_or("none"));
    }
    match std::env::var_os(MARK_DIR) {
        Some(dir) if Path::new(&dir).join(IN_WORKER).exists() => {
            std::fs::write(Path::new(&dir).join("registered"), b"").expect("write the registration note");
            // An address the call does not reach: the refusal is for the whole worker.
            check(b, Scope::route("elsewhere:pick"), "v1", None)
        }
        _ => b,
    }
}

/// Status and body of one GET: a function is what a check judges here.
fn get(port: u16, path: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    let status = raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = raw.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    (status, body)
}

/// Status of an anonymous PUT of one small object.
fn put(port: u16, path: &str) -> u16 {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let body = r#"{"name":"kumquat"}"#;
    write!(
        s,
        "PUT {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    let _ = s.read_to_string(&mut raw);
    raw.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0)
}

/// A database of its own on the server of `base`, dropped with this value.
struct ScratchDb {
    base: String,
    name: String,
    url: String,
}

impl ScratchDb {
    fn create(base: &str, case: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let name = format!("site_checks_{case}_{}_{nanos}", std::process::id());
        let authority = base.find("://").expect("a database URL") + 3;
        let slash = authority + base[authority..].find('/').expect("the URL names a database");
        let query = base[slash..].find('?').map_or("", |i| &base[slash + i..]);
        let db = Self { base: base.into(), url: format!("{}/{name}{query}", &base[..slash]), name };
        let out = db.psql(&format!("CREATE DATABASE {}", db.name));
        assert!(out.status.success(), "create a database: {}", String::from_utf8_lossy(&out.stderr));
        db
    }

    fn psql(&self, sql: &str) -> std::process::Output {
        Command::new("psql").args(["-X", "-q", "-c", sql, &self.base]).output().expect("psql on PATH")
    }
}

impl Drop for ScratchDb {
    fn drop(&mut self) {
        let _ = self.psql(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name));
    }
}

/// A host on one store. The host stops before its database is dropped.
struct StoreHost {
    _host: KillOnDrop,
    port: u16,
    _db: Option<ScratchDb>,
}

/// Start `case` on `store`, or say why this run cannot.
fn serving_on(store: Backing, dir: &Path, case: &str) -> Option<StoreHost> {
    let url = std::env::var("RESTACT_DATABASE_URL").unwrap_or_default();
    if matches!(store, Backing::Postgres) && (!cfg!(feature = "postgres") || url.is_empty()) {
        assert!(std::env::var_os("RESTACT_TEST_REQUIRE_PG").is_none(), "needs --features postgres and a database");
        eprintln!("SKIP: no PostgreSQL (--features postgres and RESTACT_DATABASE_URL)");
        return None;
    }
    // One database per host: another test's holds a different identity key or mode, which refuses the boot.
    let db = matches!(store, Backing::Postgres).then(|| ScratchDb::create(&url, case));
    let env: Vec<(&str, &str)> = match (store, &db) {
        // An empty value reads as unset.
        (Backing::Memory, _) => vec![("RESTACT_DATA_DIR", "")],
        (_, Some(db)) => vec![("RESTACT_DATABASE_URL", &db.url), ("RESTACT_PG_ALLOW_PLAINTEXT", "1")],
        (_, None) => vec![],
    };
    let (host, port) = serving(dir, case, false, &env);
    Some(StoreHost { _host: host, port, _db: db })
}

/// An unchecked host gives the object; the checked one refuses the same read.
fn judged_object(dir: &Path, case: &str, store: Backing) {
    for (case, want) in [("none", 200), (case, 422)] {
        let dir = dir.join(case);
        std::fs::create_dir(&dir).unwrap();
        let Some(host) = serving_on(store, &dir, case) else { return };
        let port = host.port;
        let path = format!("/act/zq-obj/{case}");
        let status = put(port, &path);
        assert_eq!(status, 201, "{case}: PUT answered {status}");
        let (status, body) = get(port, &path);
        assert_eq!(status, want, "{case}: {body}");
        assert_eq!(body.contains("kumquat"), want == 200, "{case}: {body}");
        if want == 422 {
            let v: serde_json::Value = serde_json::from_str(&body).expect("a problem body");
            assert_eq!(v["restact_code"], "result-refused", "{body}");
        }
    }
}

/// An unchecked host lists the object's values; the checked one names the object without them and matches no
/// filter on them.
fn judged_listing(dir: &Path, case: &str, store: Backing) {
    for (case, shown) in [("none", true), (case, false)] {
        let dir = dir.join(case);
        std::fs::create_dir(&dir).unwrap();
        let Some(host) = serving_on(store, &dir, case) else { return };
        let port = host.port;
        let prefix = format!("zq-obj/{case}-listed/");
        let status = put(port, &format!("/act/{prefix}a"));
        assert_eq!(status, 201, "{case}: PUT answered {status}");
        let listed = |query: &str| {
            let (status, body) = get(port, &format!("/act?prefix={prefix}&{query}"));
            assert_eq!(status, 200, "{case} {query}: {body}");
            let v: serde_json::Value = serde_json::from_str(&body).expect("a listing");
            v["objects"].as_array().expect("objects").clone()
        };
        let masked = listed("readMask=name");
        assert_eq!(masked.len(), 1, "{case}: {masked:?}");
        let want = if shown { serde_json::json!({"name": "kumquat"}) } else { serde_json::json!({}) };
        assert_eq!(masked[0]["values"], want, "{case}");
        assert_eq!(listed("filter=name%3Dkumquat").len(), usize::from(shown), "{case}");
    }
}

fn main() -> std::process::ExitCode {
    let names: Vec<&'static str> = CELLS.iter().map(|c| c.0).collect();
    native_driver::drive("site_checks_2373", CHILD, &names, builder, &|name| {
        let (_, case, cell) = CELLS.iter().find(|c| c.0 == name).unwrap();
        probe(case, cell)
    })
}

/// The host child: this binary with a cleared environment, on `bind`, keeping its data under `dir`.
fn command(dir: &Path, case: &str, bind: &str, isolated: bool, env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TMPDIR", std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into()))
        .env(CHILD, "1")
        .env(CASE, case)
        .env(MARK_DIR, dir)
        .env("RESTACT_BIND", bind)
        .env("RESTACT_DATA_DIR", dir.join("data"))
        .env("RESTACT_COMPILE_CACHE_DIR", dir.join("cc"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    if isolated {
        // Off, so the worker may write the marker outside its data directory.
        cmd.env("RESTACT_ISOLATION", "process").env("RESTACT_WORKER_CONFINEMENT", "off");
    }
    cmd
}

/// Start the host and wait for it to serve.
fn serving(dir: &Path, case: &str, isolated: bool, env: &[(&str, &str)]) -> (KillOnDrop, u16) {
    let mut child = command(dir, case, "127.0.0.1:0", isolated, env).spawn_owned().expect("spawn the host");
    let (out, _t1) = bound_port::spawn_reader(child.stdout.take().unwrap());
    let (err, _t2) = bound_port::spawn_reader(child.stderr.take().unwrap());
    let port = bound_port::wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    (child, port)
}

/// Run a host that must not stay up: its exit status and everything it printed. It is given a port this
/// process holds, so a host that got as far as binding says so instead of its own refusal.
fn exits(dir: &Path, case: &str, isolated: bool, env: &[(&str, &str)]) -> (ExitStatus, String) {
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let bind = held.local_addr().unwrap().to_string();
    let mut child = command(dir, case, &bind, isolated, env).spawn_owned().expect("spawn the host");
    let (out, t1) = bound_port::spawn_reader(child.stdout.take().unwrap());
    let (err, t2) = bound_port::spawn_reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(Instant::now() < deadline, "the host neither served nor exited");
        std::thread::sleep(Duration::from_millis(20));
    };
    t1.join().unwrap();
    t2.join().unwrap();
    let text = |b: &std::sync::Mutex<Vec<u8>>| String::from_utf8_lossy(&b.lock().unwrap()).into_owned();
    (status, format!("{}{}", text(&out), text(&err)))
}

fn probe(case: &str, cell: &Cell) {
    let dir = private_tempdir::private_tempdir();
    let dir = dir.path();
    match cell {
        Cell::Boots { env } => {
            serving(dir, case, false, env);
        }
        Cell::HeldPortStopsAValidHost => {
            let (status, text) = exits(dir, case, false, &[]);
            assert!(!status.success(), "{text}");
            assert!(text.contains("in use"), "the control: a host that reaches the bind fails on it: {text}");
        }
        Cell::Refuses { isolated, says } => {
            // The events and responses cells run with their surface on, which is the default.
            let (status, text) = exits(dir, case, *isolated, &[]);
            assert_eq!(status.code(), Some(1), "{text}");
            assert!(!text.contains("REST:ACT host on http://") && !text.contains("in use"), "never binds: {text}");
            let fatal: Vec<&str> = text.lines().filter(|l| l.contains("fatal")).collect();
            assert_eq!(fatal.len(), 1, "one refusal line: {text}");
            if case == "pattern" || case.starts_with("time_over") {
                assert!(!dir.join("data/store").exists(), "this list is refused before the store opens");
            }
            for word in says.iter() {
                assert!(fatal[0].to_lowercase().contains(word), "the line says {word:?}: {}", fatal[0]);
            }
        }
        // Only a served call shows that the server's engine holds the registry it built.
        Cell::Judged => {
            for (case, want) in [("none", 200), (case, 422)] {
                // One server per data directory.
                let dir = dir.join(case);
                std::fs::create_dir(&dir).unwrap();
                let (_host, port) = serving(&dir, case, false, &[]);
                let (status, body) = get(port, "/act/sc:read");
                assert_eq!(status, want, "{case}: {body}");
                if want == 422 {
                    let v: serde_json::Value = serde_json::from_str(&body).expect("a problem body");
                    assert_eq!(v["restact_code"], "result-refused", "{body}");
                    assert_eq!(v["detail"], "the site's rules refused this result", "{body}");
                }
            }
        }
        // Only a server that passes the extra time on answers a check this slow.
        Cell::SlowRead => {
            let (_host, port) = serving(dir, case, false, &[]);
            let status = put(port, "/act/zq-obj/slow");
            assert_eq!(status, 201, "PUT answered {status}");
            let start = Instant::now();
            let (status, body) = get(port, "/act/zq-obj/slow");
            assert_eq!(status, 200, "{body}");
            assert!(start.elapsed() >= SLOW, "the check ran");
        }
        Cell::JudgedObject { store } => judged_object(dir, case, *store),
        Cell::JudgedListing { store } => judged_listing(dir, case, *store),
        Cell::Call { isolated, worker_registers } => {
            if *worker_registers {
                std::fs::write(dir.join(IN_WORKER), b"").unwrap();
            }
            let (_host, port) = serving(dir, case, *isolated, &[]);
            // Twice: the refusal is for every call, not only the first.
            for _ in 0..2 {
                let (status, _, body) = native_driver::post(port, "/act/sc:mark");
                if *worker_registers {
                    assert_eq!(status, 500, "{body}");
                    let v: serde_json::Value = serde_json::from_str(&body).expect("a problem body");
                    assert_eq!(v["restact_code"], "internal", "{body}");
                    assert!(dir.join("registered").exists(), "the worker did register");
                    assert!(!dir.join("ran").exists(), "no guest code ran");
                } else {
                    assert_eq!(status, 200, "{body}");
                    assert!(body.contains(&format!("worker={isolated}")), "{body}");
                    assert!(dir.join("ran").exists(), "the control: this setup does write the marker");
                }
            }
        }
    }
}
