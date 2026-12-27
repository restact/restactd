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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use restactd::site_checks::{Hook, Preparation, PrepareCall, Scope, SiteResult, Skip};
use restactd::{
    HostBuilder, InvocationError, NativeCtx, NativeVerbSpec, Policy, RouteContext, RouteResponse, VerbKind,
};
use serde_json::{json, Value};

#[path = "support/bound_port.rs"]
mod bound_port;
#[path = "common/kill_on_drop.rs"]
mod kill_on_drop;
#[path = "support/native_driver.rs"]
mod native_driver;
#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "common/shared_compile_cache.rs"]
mod shared_compile_cache;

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
    IsolatedBoots,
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
    /// A scenario on one executor backend, over one host.
    Run {
        scenario: Scenario,
        isolated: bool,
    },
}

#[derive(Clone, Copy)]
enum Scenario {
    ClosingMatrix,
    KeepsState,
    ConfinedHookOpensAFile,
    RefusedActionLeavesNoWrite,
    LateHook,
    FailingHook,
    Preparations,
    PreparationReadsTheTreesWrite,
    WebhookSender,
    JudgedAtItsOwnAddress,
    RelativeLocation,
}

#[derive(Clone, Copy)]
enum Backing {
    Memory,
    File,
    Postgres,
}

/// Each cell's name, the list its host registers, and what it asserts.
const CELLS: &[(&str, &str, Cell)] = &[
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
    ("a_check_on_events_boots", "no_events_skip", Cell::Boots { env: &[] }),
    ("a_check_on_responses_boots", "no_responses_skip", Cell::Boots { env: &[] }),
    ("process_isolation_with_a_check_boots", "valid_check", Cell::IsolatedBoots),
    ("process_isolation_with_a_preparation_boots", "valid_prepare", Cell::IsolatedBoots),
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
    ("closing_matrix_in_process", "matrix", Cell::Run { scenario: Scenario::ClosingMatrix, isolated: false }),
    ("closing_matrix_isolated", "matrix", Cell::Run { scenario: Scenario::ClosingMatrix, isolated: true }),
    (
        "a_hook_keeps_state_in_the_servers_process_in_process",
        "state",
        Cell::Run { scenario: Scenario::KeepsState, isolated: false },
    ),
    (
        "a_hook_keeps_state_in_the_servers_process_isolated",
        "state",
        Cell::Run { scenario: Scenario::KeepsState, isolated: true },
    ),
    (
        "a_hook_opens_a_file_beside_a_confined_worker",
        "opens_file",
        Cell::Run { scenario: Scenario::ConfinedHookOpensAFile, isolated: true },
    ),
    (
        "a_refused_action_leaves_no_write_and_frees_its_key_in_process",
        "refuse_once",
        Cell::Run { scenario: Scenario::RefusedActionLeavesNoWrite, isolated: false },
    ),
    (
        "a_refused_action_leaves_no_write_and_frees_its_key_isolated",
        "refuse_once",
        Cell::Run { scenario: Scenario::RefusedActionLeavesNoWrite, isolated: true },
    ),
    ("a_late_hook_is_504_in_process", "late", Cell::Run { scenario: Scenario::LateHook, isolated: false }),
    ("a_late_hook_is_504_isolated", "late", Cell::Run { scenario: Scenario::LateHook, isolated: true }),
    ("a_failing_hook_is_500_in_process", "failing", Cell::Run { scenario: Scenario::FailingHook, isolated: false }),
    ("a_failing_hook_is_500_isolated", "failing", Cell::Run { scenario: Scenario::FailingHook, isolated: true }),
    (
        "a_preparation_shapes_the_call_in_process",
        "prepared",
        Cell::Run { scenario: Scenario::Preparations, isolated: false },
    ),
    (
        "a_preparation_shapes_the_call_isolated",
        "prepared",
        Cell::Run { scenario: Scenario::Preparations, isolated: true },
    ),
    (
        "a_preparation_reads_the_trees_write_in_process",
        "tree_read",
        Cell::Run { scenario: Scenario::PreparationReadsTheTreesWrite, isolated: false },
    ),
    (
        "a_preparation_reads_the_trees_write_isolated",
        "tree_read",
        Cell::Run { scenario: Scenario::PreparationReadsTheTreesWrite, isolated: true },
    ),
    (
        "a_delivery_is_judged_with_its_sender_in_process",
        "sender",
        Cell::Run { scenario: Scenario::WebhookSender, isolated: false },
    ),
    (
        "a_delivery_is_judged_with_its_sender_isolated",
        "sender",
        Cell::Run { scenario: Scenario::WebhookSender, isolated: true },
    ),
    (
        "a_child_and_a_hook_are_judged_as_themselves_in_process",
        "recording",
        Cell::Run { scenario: Scenario::JudgedAtItsOwnAddress, isolated: false },
    ),
    (
        "a_child_and_a_hook_are_judged_as_themselves_isolated",
        "recording",
        Cell::Run { scenario: Scenario::JudgedAtItsOwnAddress, isolated: true },
    ),
    (
        "a_check_sees_the_location_that_is_served_in_process",
        "located",
        Cell::Run { scenario: Scenario::RelativeLocation, isolated: false },
    ),
    (
        "a_check_sees_the_location_that_is_served_isolated",
        "located",
        Cell::Run { scenario: Scenario::RelativeLocation, isolated: true },
    ),
];

const MARKER: &str = "kumquat";
const WORD: &str = "heron";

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

/// The matrix's one rule: no string it is shown holds the marker, and a result with no strings is refused.
fn unmarked(r: &SiteResult<'_>) -> bool {
    r.strings().is_some_and(|all| !all.iter().any(|t| t.contains(MARKER)))
}

/// The marker directory of the host child.
fn mark_dir() -> std::path::PathBuf {
    std::env::var_os(MARK_DIR).map(Into::into).unwrap_or_default()
}

/// Appends one line that says what a check saw.
fn note(r: &SiteResult<'_>) {
    let line = format!("{} {}\n", r.route(), r.caller().subject.as_deref().unwrap_or("-"));
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(mark_dir().join("seen"))
        .and_then(|mut f| f.write_all(line.as_bytes()))
        .expect("write the note");
}

/// Appends the `Location` a check was shown.
fn note_location(r: &SiteResult<'_>) -> bool {
    for (_, value) in r.headers().unwrap_or_default().iter().filter(|(name, _)| name == "location") {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(mark_dir().join("located"))
            .and_then(|mut f| writeln!(f, "{value}"))
            .expect("write the location");
    }
    true
}

/// An input the preparation chose, for an echo verb.
fn planned(input: &'static str) -> impl Fn(&mut PrepareCall<'_>) -> Option<Preparation> + Send + Sync + 'static {
    move |_| Some(Preparation::accept(|a| !a.value().to_string().contains("no-go")).input(json!(input)))
}

fn register(b: HostBuilder, case: &str) -> HostBuilder {
    match case {
        "matrix" => b.register_site_check(Scope::under("/"), "v1", Hook::new(unmarked)),
        "located" => b.register_site_check(Scope::under("/"), "v1", Hook::new(note_location)),
        "state" => {
            let calls = AtomicUsize::new(0);
            b.register_site_check(
                Scope::route("sc:read"),
                "v1",
                Hook::new(move |_: &SiteResult<'_>| {
                    std::fs::write(mark_dir().join("hook-pid"), std::process::id().to_string()).expect("write the pid");
                    calls.fetch_add(1, Ordering::SeqCst) == 0
                }),
            )
        }
        "opens_file" => b.register_site_check(
            Scope::route("sc:read"),
            "v1",
            Hook::new(|_: &SiteResult<'_>| {
                std::fs::read_to_string(mark_dir().join("site-rules")).map(|s| s.trim() == "allow")
            }),
        ),
        "refuse_once" => {
            let calls = AtomicUsize::new(0);
            b.register_site_check(
                Scope::route("sc-obj/x:save"),
                "v1",
                Hook::new(move |_: &SiteResult<'_>| calls.fetch_add(1, Ordering::SeqCst) > 0),
            )
        }
        "late" => b.register_site_check(
            Scope::route("sc:slow"),
            "v1",
            Hook::new(|_: &SiteResult<'_>| {
                // The hook's own delay, far past the verb's deadline.
                std::thread::sleep(Duration::from_secs(20));
                true
            }),
        ),
        "failing" => {
            let calls = AtomicUsize::new(0);
            b.register_site_check(
                Scope::route("sc:read"),
                "v1",
                Hook::new(move |_: &SiteResult<'_>| match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => Err("the rules are not loaded"),
                    1 => panic!("the hook's own fault"),
                    _ => Ok(true),
                }),
            )
        }
        "prepared" => b
            .register_site_prepare("pr/replace:f", "v1", planned("replaced"))
            .register_site_prepare("pr/bytes:f", "v2", |_: &mut PrepareCall<'_>| {
                Some(Preparation::accept(|_| true).input(json!("0123456789abcdef")).max_bytes(5))
            })
            .register_site_prepare("pr/refused:f", "v3", planned("no-go"))
            .register_site_prepare("pr/allowed:f", "v4", planned("yes-go")),
        "tree_read" => b.register_site_prepare("prep/kid:f", "v1", |c: &mut PrepareCall<'_>| {
            c.read("prep-doc/one", "word", "alice").map(|v| Some(Preparation::accept(|_| true).input(v)))
        }),
        "sender" => b.register_site_check(
            Scope::route("wh/s:v"),
            "v1",
            Hook::new(|r: &SiteResult<'_>| r.caller().subject.as_deref() == Some("bob")),
        ),
        "recording" => b.register_site_check(
            Scope::under("/"),
            "v1",
            Hook::new(|r: &SiteResult<'_>| {
                note(r);
                true
            }),
        ),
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

fn native(
    b: HostBuilder,
    route: &str,
    kind: VerbKind,
    handler: impl Fn(&mut NativeCtx) -> Result<Vec<u8>, InvocationError> + Send + Sync + 'static,
) -> HostBuilder {
    b.register_native_verb(route, NativeVerbSpec::new(kind, Policy::default_for("anonymous")), Arc::new(handler))
}

fn said(word: &str) -> Vec<u8> {
    json!(word).to_string().into_bytes()
}

/// Natives resolve in the worker as in the server, so they are registered in both.
fn matrix_natives(mut b: HostBuilder) -> HostBuilder {
    for (tag, word) in [("ok", WORD), ("no", MARKER)] {
        b = native(b, &format!("nat/{tag}/say:f"), VerbKind::Function, move |_| Ok(said(word)));
        b = native(b, &format!("nat/{tag}/do:h"), VerbKind::Action, move |_| Ok(said(word)));
        b = native(b, &format!("nat/{tag}/fail:f"), VerbKind::Function, move |_| {
            Err(InvocationError { code: "conflict".into(), message: word.into() })
        });
        b = native(b, &format!("nat/{tag}/code:f"), VerbKind::Function, move |_| {
            Err(InvocationError { code: word.into(), message: "oops".into() })
        });
    }
    let mut writes = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    writes.granted_data = true;
    b = b.register_native_verb(
        "sc-obj/x:save",
        writes,
        Arc::new(|ctx: &mut NativeCtx| {
            ctx.set("word", "saved")?;
            Ok(said("saved"))
        }),
    );
    b = native(b, "sc:slow", VerbKind::Function, |_| Ok(said("slow")));
    // The door an embedder's own route takes to a verb.
    b.register_route(
        "GET",
        "/x/{tag}",
        Arc::new(|rc: RouteContext| {
            let route = match rc.path.rsplit('/').next() {
                Some("no") => "f/no:f",
                Some("typed") => "xt/ok:h",
                _ => "f/ok:f",
            };
            let text = match rc.exec.invoke(route, None, rc.caller(), Vec::new()) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(e) => format!("{}|{}", e.code, e.message),
            };
            Ok(RouteResponse::json(json!(text).to_string().into_bytes()))
        }),
    )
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
    let b = matrix_natives(b);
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

// ---- a client of the host child ---------------------------------------------------------------------

struct Resp {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Resp {
    /// Everything that came over the wire, percent escapes also decoded, so a name hidden by them is seen.
    fn all_text(&self) -> String {
        let text = format!("{}\n{}", self.head, String::from_utf8_lossy(&self.body));
        format!("{text}\n{}", unescaped(&text))
    }

    fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

fn unescaped(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).filter(|h| b[i] == b'%' && h.iter().all(u8::is_ascii_hexdigit));
        match hex {
            Some(h) => {
                out.push(u8::from_str_radix(std::str::from_utf8(h).unwrap(), 16).unwrap());
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn request(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Resp {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(90))).unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || matches!(method, "POST" | "PUT") {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    Resp { status, head, body: raw.get(split + 4..).unwrap_or_default().to_vec() }
}

const JWT_SECRET: &str = "site-checks-suite-secret-padding-to-32-bytes";
const WEBHOOK_KEY: &str = "site-checks-webhook-key-padding-to-32-bytes";

fn bearer(sub: &str) -> String {
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let exp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 3_600;
    let signed = format!(
        "{}.{}",
        b64(br#"{"alg":"HS256","typ":"JWT"}"#),
        b64(json!({"sub": sub, "exp": exp}).to_string().as_bytes())
    );
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, JWT_SECRET.as_bytes());
    format!("Bearer {signed}.{}", b64(ring::hmac::sign(&key, signed.as_bytes()).as_ref()))
}

/// One request as <sub>, with a JSON content type unless <headers> names one.
fn as_user(port: u16, sub: &str, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Resp {
    let auth = bearer(sub);
    let mut all = vec![("Authorization", auth.as_str())];
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
        all.push(("Content-Type", "application/json"));
    }
    all.extend_from_slice(headers);
    request(port, method, path, &all, body.as_bytes())
}

/// Deploys a script as alice. <query> states the kind.
fn deploy(port: u16, route: &str, query: &str, source: &str) {
    assert!(query.contains("kind="), "every deploy states its kind: {route}");
    // Object binding is strict: the object is there before its verb.
    let object = route.rsplit_once(':').expect("a route").0;
    {
        let object = object.split("/{").next().unwrap_or(object);
        let r = as_user(port, "alice", "PUT", &format!("/act/{object}"), &[], "{}");
        assert!(r.status < 300, "create {object}: {} {}", r.status, r.body_text());
    }
    let path = format!("/act/modules?verb={route}&exec=public&wall_ms=30000&llm=deny&lang=text/javascript&{query}");
    let path = if query.contains("wall_ms=") { path.replace("&wall_ms=30000", "") } else { path };
    let event = if query.contains("event=") { "" } else { "&event=deny" };
    let r = as_user(port, "alice", "POST", &format!("{path}{event}"), &[("Content-Type", "text/javascript")], source);
    assert_eq!(r.status, 201, "deploy {route}: {}", r.body_text());
}

/// The JS runner, or <None> after printing why the cell skips.
fn js_runner() -> Option<String> {
    let path = std::env::var("RESTACT_JS_RUNNER_WASM").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm").into()
    });
    if Path::new(&path).exists() {
        return Some(path);
    }
    assert!(std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"), "the JS runner is not built");
    eprintln!("SKIP: the JS runner is not built (scripts/build-js-runner.sh)");
    None
}

/// A host with authentication, the script tier, MCP and a secrets mount.
fn site(dir: &Path, case: &str, isolated: bool, runner: &str, extra: &[(&str, &str)]) -> (KillOnDrop, u16) {
    let secrets = dir.join("secrets.json");
    std::fs::write(&secrets, b"{}").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let url = format!("file:{}", secrets.display());
    let mut env = vec![
        ("RESTACT_JWT_SECRET", JWT_SECRET),
        ("RESTACT_JS_RUNNER_WASM", runner),
        ("RESTACT_MCP", "1"),
        ("RESTACT_SECRETS_URL", url.as_str()),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
    ];
    env.extend_from_slice(extra);
    serving(dir, case, isolated, &env)
}

/// A verb whose delivery must carry a GitHub signature made with the webhook key.
fn webhook_verb(port: u16, route: &str, name: &str, source: &str) {
    let slot = format!("/act/ws/1/secrets/{name}");
    let verifiers = json!([{"route": route, "owner": "alice"}]).to_string();
    let r = as_user(port, "alice", "PUT", &slot, &[], &json!({"verifiers": verifiers}).to_string());
    assert!(r.status < 300, "the secret slot: {}", r.status);
    let r = as_user(port, "alice", "POST", &format!("{slot}:seal"), &[], &json!({"value": WEBHOOK_KEY}).to_string());
    assert!(r.status < 300, "seal: {}", r.status);
    let query =
        format!("kind=action&http=true&request_headers=x-github-event&verify=github&verify_secret=ws/1/secrets/{name}");
    deploy(port, route, &query, source);
}

/// One signed delivery, sent with <sub>'s bearer when given.
fn deliver(port: u16, route: &str, sub: Option<&str>, payload: &str) -> Resp {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, WEBHOOK_KEY.as_bytes());
    let mac: String = ring::hmac::sign(&key, payload.as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let signature = format!("sha256={mac}");
    let auth = sub.map(bearer);
    let mut headers = vec![
        ("Content-Type", "application/json"),
        ("X-Github-Event", "push"),
        ("X-Hub-Signature-256", signature.as_str()),
    ];
    if let Some(auth) = &auth {
        headers.push(("Authorization", auth.as_str()));
    }
    request(port, "POST", &format!("/act/{route}"), &headers, payload.as_bytes())
}

/// An open event stream of alice's.
struct Stream {
    s: TcpStream,
    seen: Vec<u8>,
}

impl Stream {
    fn open(port: u16, path: &str, last_event_id: Option<u64>) -> Stream {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let resume = last_event_id.map(|id| format!("Last-Event-ID: {id}\r\n")).unwrap_or_default();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {}\r\nAccept: text/event-stream\r\n{resume}\r\n",
            bearer("alice")
        )
        .unwrap();
        let mut stream = Stream { s, seen: Vec::new() };
        // The server subscribes before it answers, so an event published from here on is sent.
        stream.through("\r\n\r\n");
        stream
    }

    /// Reads until <mark> has arrived, or the stream stays quiet; answers all of it so far.
    fn through(&mut self, mark: &str) -> String {
        let mut buf = [0; 4096];
        while !String::from_utf8_lossy(&self.seen).contains(mark) {
            match self.s.read(&mut buf) {
                Ok(n) if n > 0 => self.seen.extend_from_slice(&buf[..n]),
                _ => break,
            }
        }
        String::from_utf8_lossy(&self.seen).into_owned()
    }
}

// ---- the closing matrix ------------------------------------------------------------------------------

/// What one exit gave: its status and all text that came with it.
struct Got {
    status: u16,
    text: String,
}

impl From<Resp> for Got {
    fn from(r: Resp) -> Self {
        Got { status: r.status, text: r.all_text() }
    }
}

/// One exit, run with the harmless word (<tag> "ok") and then with the marker ("no").
struct Row {
    name: &'static str,
    send: Box<dyn Fn(&str) -> Got>,
    usual: u16,
    refused: u16,
    /// The control's answer holds no content.
    mute: bool,
    /// A HEAD, whose refusal has no body to name its code.
    head: bool,
}

fn row(name: &'static str, send: impl Fn(&str) -> Got + 'static) -> Row {
    Row { name, send: Box::new(send), usual: 200, refused: 422, mute: false, head: false }
}

impl Row {
    fn answers(mut self, usual: u16, refused: u16) -> Self {
        (self.usual, self.refused) = (usual, refused);
        self
    }

    fn head(mut self) -> Self {
        (self.mute, self.head) = (true, true);
        self
    }

    fn mute(mut self) -> Self {
        self.mute = true;
        self
    }

    /// What is wrong with this row, if anything. A 422 must be the refusal of a check.
    fn faults(&self) -> Vec<String> {
        let mut wrong = Vec::new();
        let control = (self.send)("ok");
        if control.status != self.usual {
            wrong.push(format!("control: status {} for {}: {}", control.status, self.usual, excerpt(&control.text)));
        } else if !self.mute && !control.text.contains(WORD) {
            wrong.push(format!("control: the word does not go out: {}", excerpt(&control.text)));
        }
        let got = (self.send)("no");
        if got.text.to_lowercase().contains(MARKER) {
            wrong.push(format!("the marker left the server: {}", excerpt(&got.text)));
        }
        if got.status != self.refused {
            wrong.push(format!("status {} for {}: {}", got.status, self.refused, excerpt(&got.text)));
        } else if self.refused == 422 && !self.head && !got.text.contains("result-refused") {
            wrong.push(format!("no result-refused: {}", excerpt(&got.text)));
        }
        wrong.into_iter().map(|w| format!("{}: {w}", self.name)).collect()
    }
}

/// The end of an exit's text, enough to name what it sent.
fn excerpt(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars[chars.len().saturating_sub(300)..].iter().collect()
}

fn word(tag: &str) -> &'static str {
    if tag == "ok" {
        WORD
    } else {
        MARKER
    }
}

fn js_string(s: &str) -> String {
    Value::from(s).to_string()
}

/// A plain verb that answers the word. A returned string is sent as it is, so it is written as JSON here.
fn answers(tag: &str) -> String {
    format!("function invoke(i){{ return JSON.stringify({}); }}", js_string(word(tag)))
}

/// An HTTP verb: <body> is a script expression, <before> runs first.
fn handle(before: &str, body: &str) -> String {
    format!("function handle(i){{ {before} return {{body: {body}}}; }}")
}

/// The answer of a verb that answers <word> as a JSON string.
fn json_word(tag: &str) -> String {
    js_string(&Value::from(word(tag)).to_string())
}

/// A statement that throws the host's own error form, whose message goes out to any caller.
fn js_raise(tag: &str) -> String {
    let w = word(tag);
    format!(r#"function invoke(i){{ throw new Error("\u{{1}}restact-host-error\u{{1}}conflict\u{{1}}{w}"); }}"#)
}

fn mcp(port: u16, tool: &str, arguments: Value) -> Got {
    let call =
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}});
    let fields = [("Accept", "application/json, text/event-stream"), ("Mcp-Protocol-Version", "2025-11-25")];
    let r = as_user(port, "alice", "POST", "/mcp", &fields, &call.to_string());
    let result = &r.json()["result"];
    let status = match (r.status, result["isError"].as_bool()) {
        (200, Some(true)) => result["structuredContent"]["status"].as_u64().unwrap_or(0) as u16,
        (200, Some(false)) => 200,
        _ => 0,
    };
    Got { status, text: r.all_text() }
}

/// Deploys and stores what the rows call, one instance for each word.
fn matrix_setup(port: u16) {
    for tag in ["ok", "no"] {
        let w = word(tag);
        deploy(port, &format!("f/{tag}:f"), "kind=function", &answers(tag));
        deploy(
            port,
            &format!("fp/{tag}:f"),
            &format!("kind=function&calls=f/{tag}:f"),
            &format!("function invoke(i){{ return compose(\"f/{tag}:f\"); }}"),
        );
        deploy(port, &format!("et/{tag}:f"), "kind=function", &js_raise(tag));
        deploy(
            port,
            &format!("es/{tag}:h"),
            "kind=action&http=true&redirects=none",
            &handle(&format!("response.setHeader({}, \"1\");", js_string(&format!("x-{w}"))), "\"\\\"x\\\"\""),
        );
        deploy(port, &format!("ek/{tag}:f"), "kind=function", &js_raise(tag));
        deploy(
            port,
            &format!("ep/{tag}:f"),
            &format!("kind=function&calls=ek/{tag}:f"),
            &format!("function invoke(i){{ return compose(\"ek/{tag}:f\"); }}"),
        );

        let http = "kind=action&http=true&redirects=none";
        deploy(port, &format!("rb/{tag}:h"), http, &handle("", &json_word(tag)));
        let header = |name: &str, value: String| {
            handle(&format!("response.setHeader({}, {});", js_string(name), js_string(&value)), "\"\\\"x\\\"\"")
        };
        deploy(port, &format!("rl/{tag}:h"), http, &header("content-language", w.into()));
        deploy(
            port,
            &format!("rd/{tag}:h"),
            http,
            &header("content-disposition", format!("attachment; filename=\"{w}\"")),
        );
        // The first letter is escaped, so only the decoded name holds the word.
        let encoded = format!("attachment; filename*=UTF-8''%{:02x}{}", w.as_bytes()[0], &w[1..]);
        deploy(port, &format!("rf/{tag}:h"), http, &header("content-disposition", encoded));
        deploy(
            port,
            &format!("ro/{tag}:h"),
            "kind=action&http=true&redirects=same-origin",
            &handle(
                &format!("response.setStatus(303); response.setHeader(\"location\", {});", js_string(&format!("/{w}"))),
                "\"\"",
            ),
        );
        deploy(port, &format!("rn/{tag}:h"), http, &handle("response.setStatus(404);", &json_word(tag)));
        // A body with no strings is refused, so the control sends the word as text.
        let binary = if tag == "ok" {
            js_string(w)
        } else {
            format!("new Uint8Array([255,{}])", w.bytes().map(|b| b.to_string()).collect::<Vec<_>>().join(","))
        };
        deploy(
            port,
            &format!("rx/{tag}:h"),
            "kind=action&http=true&redirects=none&produces=text/plain",
            &handle("", &binary),
        );
        webhook_verb(port, &format!("rw/{tag}:v"), tag, &handle("", &json_word(tag)));
        deploy(port, &format!("rk/{tag}:h"), "kind=function&http=true&redirects=none", &handle("", &json_word(tag)));
        deploy(
            port,
            &format!("rp/{tag}:h"),
            &format!("{http}&calls=rk/{tag}:h"),
            &handle("", &format!("JSON.stringify(compose(\"rk/{tag}:h\", \"\"))")),
        );

        deploy(port, &format!("xu/{tag}:h"), "kind=action", &answers(tag));

        // Objects. The writes are not judged: they answer no representation.
        let put = |path: String, members: Value| {
            let r = as_user(port, "alice", "PUT", &path, &[], &members.to_string());
            assert!(r.status < 300, "seed {path}: {} {}", r.status, r.body_text());
        };
        put(format!("/act/toys/{tag}"), json!({"name": w}));
        put(format!("/act/toys/up-{tag}"), json!({}));
        put(format!("/act/acc/{tag}"), json!({}));
        deploy(port, &format!("acc/{tag}:get"), "kind=function", &answers(tag));
        put(format!("/act/acu/{tag}"), json!({}));
        deploy(port, &format!("acu/{tag}:update"), "kind=action", &answers(tag));
        put(format!("/act/lst-{tag}/a"), json!({"name": w}));

        for topic in [
            format!("evl-{tag}/room"),
            format!("evr-{tag}/room"),
            format!("evs-{tag}/room"),
            format!("evs-{tag}/room/kid"),
        ] {
            put(format!("/act/{topic}"), json!({}));
        }
        for (verb, topic) in [("evl", "evl"), ("evr", "evr"), ("evs", "evs")] {
            let kid = if verb == "evs" { "/kid" } else { "" };
            let publish = |name: &str, said: &str| {
                format!(
                    "publish(\"{topic}-{tag}/room{kid}\", \"{name}\", {});",
                    js_string(&json!({"say": said}).to_string())
                )
            };
            // The harmless event comes last, so its arrival shows the one before it was decided.
            let source = format!(
                "function invoke(i){{ {}{} return JSON.stringify(\"sent\"); }}",
                if tag == "no" { publish("ping", MARKER) } else { String::new() },
                publish("pong", WORD),
            );
            deploy(port, &format!("say-{verb}/{tag}:h"), "kind=action&event=allow", &source);
        }
    }
}

fn matrix_rows(port: u16) -> Vec<Row> {
    let get = move |path: String, headers: &'static [(&'static str, &'static str)]| -> Got {
        as_user(port, "alice", "GET", &path, headers, "").into()
    };
    let head = move |path: String| -> Got { as_user(port, "alice", "HEAD", &path, &[], "").into() };
    let post = move |path: String| -> Got { as_user(port, "alice", "POST", &path, &[], "{}").into() };
    let put = move |path: String, name: &str| -> Got {
        as_user(port, "alice", "PUT", &path, &[], &json!({"name": name}).to_string()).into()
    };
    const ANY: &[(&str, &str)] = &[("If-None-Match", "*")];
    let publish = move |verb: &str, tag: &str| {
        let r = as_user(port, "alice", "POST", &format!("/act/say-{verb}/{tag}:h"), &[], "{}");
        assert_eq!(r.status, 200, "publish: {}", r.body_text());
    };
    // A stream's status is that of its opening; the text is what it sent.
    let events = |seen: String| {
        let status = if seen.contains("event: pong") { 200 } else { 0 };
        Got { status, text: unescaped(&seen) }
    };
    let listing = move |query: String| -> (u16, Vec<Value>, String) {
        let r = as_user(port, "alice", "GET", &format!("/act?{query}"), &[], "");
        let objects = r.json()["objects"].as_array().cloned().unwrap_or_default();
        (r.status, objects, r.all_text())
    };
    vec![
        row("function GET", move |t| get(format!("/act/f/{t}:f"), &[])),
        row("function HEAD", move |t| head(format!("/act/f/{t}:f"))).head(),
        row("function old tag", move |t| get(format!("/act/f/{t}:f"), ANY)).answers(304, 422).mute(),
        row("function inherited address", move |t| get(format!("/act/f/{t}/deep/er:f"), &[])),
        row("function composed child", move |t| get(format!("/act/fp/{t}:f"), &[])),
        row("function call_function", move |t| mcp(port, "call_function", json!({"route": format!("f/{t}:f")}))),
        row("function native", move |t| get(format!("/act/nat/{t}/say:f"), &[])),
        row("error thrown text", move |t| get(format!("/act/et/{t}:f"), &[])).answers(409, 422),
        row("error thrown code, native", move |t| get(format!("/act/nat/{t}/code:f"), &[])).answers(422, 422),
        row("error refused setter", move |t| post(format!("/act/es/{t}:h"))).answers(500, 422),
        row("error passed on from a child", move |t| get(format!("/act/ep/{t}:f"), &[])).answers(409, 422),
        row("error native", move |t| get(format!("/act/nat/{t}/fail:f"), &[])).answers(409, 422),
        row("object GET", move |t| get(format!("/act/toys/{t}"), &[])),
        row("object HEAD", move |t| head(format!("/act/toys/{t}"))).head(),
        row("object old tag", move |t| get(format!("/act/toys/{t}"), ANY)).answers(304, 422).mute(),
        row("object empty query", move |t| get(format!("/act/toys/{t}?&"), &[])),
        row("object get_object", move |t| mcp(port, "get_object", json!({"path": format!("toys/{t}")}))),
        row("object read an accessor takes", move |t| get(format!("/act/acc/{t}"), &[])),
        // A write answers no representation, so its status is the same and nothing is shown.
        row("object PUT that creates", move |t| put(format!("/act/toys/new-{t}"), word(t))).answers(201, 201).mute(),
        row("object PUT that updates", move |t| put(format!("/act/toys/up-{t}"), word(t))).answers(204, 204).mute(),
        row("response body", move |t| post(format!("/act/rb/{t}:h"))),
        row("response Content-Language", move |t| post(format!("/act/rl/{t}:h"))),
        row("response Content-Disposition", move |t| post(format!("/act/rd/{t}:h"))),
        row("response encoded filename*", move |t| post(format!("/act/rf/{t}:h"))),
        row("response Location", move |t| post(format!("/act/ro/{t}:h"))).answers(303, 422),
        row("response 404", move |t| post(format!("/act/rn/{t}:h"))).answers(404, 422),
        row("response binary body", move |t| post(format!("/act/rx/{t}:h"))),
        row("response webhook delivery", move |t| {
            deliver(port, &format!("rw/{t}:v"), Some("bob"), &json!({"of": t}).to_string()).into()
        }),
        row("response HTTP child passed on", move |t| post(format!("/act/rp/{t}:h"))),
        row("action uploaded", move |t| post(format!("/act/xu/{t}:h"))),
        row("action native", move |t| post(format!("/act/nat/{t}/do:h"))),
        row("action by accessor", move |t| put(format!("/act/acu/{t}"), "x")),
        row("action call_action", move |t| mcp(port, "call_action", json!({"route": format!("xu/{t}:h")}))),
        row("action with an Idempotency-Key", move |t| {
            let key = format!("key-{t}");
            as_user(port, "alice", "POST", &format!("/act/xu/{t}:h"), &[("Idempotency-Key", &key)], "{}").into()
        }),
        row("listing with a mask", move |t| {
            let (status, objects, text) = listing(format!("prefix=lst-{t}/&readMask=name"));
            // The object is named either way; only its values are judged.
            Got { status: if objects.len() == 1 { status } else { 0 }, text }
        })
        .answers(200, 200),
        row("listing with a filter", move |t| {
            let (status, objects, text) = listing(format!("prefix=lst-{t}/&readMask=name&filter=name%3D{}", word(t)));
            let matched = usize::from(t == "ok");
            Got { status: if objects.len() == matched { status } else { 0 }, text }
        })
        .answers(200, 200),
        row("live event", move |t| {
            let mut stream = Stream::open(port, &format!("/act/evl-{t}/room"), None);
            publish("evl", t);
            events(stream.through("event: pong"))
        })
        .answers(200, 200),
        row("replayed event", move |t| {
            publish("evr", t);
            events(Stream::open(port, &format!("/act/evr-{t}/room"), Some(0)).through("event: pong"))
        })
        .answers(200, 200),
        row("subtree event", move |t| {
            let mut stream = Stream::open(port, &format!("/act/evs-{t}/room?scope=subtree"), None);
            publish("evs", t);
            events(stream.through("event: pong"))
        })
        .answers(200, 200),
    ]
}

/// The last door, which answers inside its own body: an embedder's route that invokes a verb.
fn invoke_from_a_route(port: u16) -> Vec<String> {
    let said = |t: &str| as_user(port, "alice", "GET", &format!("/x/{t}"), &[], "").all_text();
    let (ok, no) = (said("ok"), said("no"));
    let mut wrong = Vec::new();
    if !ok.contains(WORD) {
        wrong.push(format!("core.invoke: control: {ok}"));
    }
    if no.contains(MARKER) || !no.contains("result-refused|") {
        wrong.push(format!("core.invoke: {no}"));
    }
    // With no HTTP entry the server is told the declared type, while the check is shown the one the verb chose.
    let typed = format!(
        "function handle(i){{ return {{headers: {{'content-type': 'text/csv'}}, body: {}}}; }}",
        js_string(WORD)
    );
    deploy(port, "xt/ok:h", "kind=action&http=true&produces=text/plain&http_produces=text/csv", &typed);
    let typed = said("typed");
    if !typed.contains(WORD) {
        wrong.push(format!("core.invoke of a verb that chooses its type: {typed}"));
    }
    wrong
}

// ---- scenarios on a backend ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn landlock_here() -> bool {
    use landlock::{Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, ABI};
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V1))
        .is_ok()
}

#[cfg(not(target_os = "linux"))]
fn landlock_here() -> bool {
    false
}

#[track_caller]
fn assert_refusal(r: &Resp) {
    assert_eq!(r.status, 422, "{}", r.body_text());
    assert_eq!(r.json()["restact_code"], "result-refused", "{}", r.body_text());
}

fn scenario_run(dir: &Path, case: &str, scenario: Scenario, isolated: bool) {
    match scenario {
        Scenario::ClosingMatrix => {
            let Some(runner) = js_runner() else { return };
            let (_host, port) = site(dir, case, isolated, &runner, &[]);
            matrix_setup(port);
            let mut wrong: Vec<String> = matrix_rows(port).iter().flat_map(Row::faults).collect();
            wrong.extend(invoke_from_a_route(port));
            assert!(wrong.is_empty(), "{} row(s) wrong:\n{}", wrong.len(), wrong.join("\n"));
        }
        Scenario::KeepsState => {
            let (host, port) = serving(dir, case, isolated, &[]);
            assert_eq!(request(port, "GET", "/act/sc:read", &[], b"").status, 200, "the first call");
            assert_refusal(&request(port, "GET", "/act/sc:read", &[], b""));
            let ran_in = std::fs::read_to_string(dir.join("hook-pid")).expect("the hook wrote its pid");
            assert_eq!(ran_in, host.id().to_string(), "the hook runs in the server's process");
        }
        Scenario::ConfinedHookOpensAFile => {
            if !landlock_here() {
                eprintln!("SKIP: the kernel does not support Landlock");
                return;
            }
            std::fs::write(dir.join("site-rules"), "allow").unwrap();
            let (_host, port) = serving(dir, case, isolated, &[("RESTACT_WORKER_CONFINEMENT", "required")]);
            let r = request(port, "GET", "/act/sc:read", &[], b"");
            assert_eq!(r.status, 200, "{}", r.body_text());
            // The control: the hook did read the file.
            std::fs::write(dir.join("site-rules"), "deny").unwrap();
            assert_refusal(&request(port, "GET", "/act/sc:read", &[], b""));
        }
        Scenario::RefusedActionLeavesNoWrite => {
            let (_host, port) = serving(dir, case, isolated, &[]);
            assert_eq!(put(port, "/act/sc-obj/x"), 201);
            let call = || request(port, "POST", "/act/sc-obj/x:save", &[("Idempotency-Key", "once")], b"{}");
            let stored = || request(port, "GET", "/act/sc-obj/x", &[], b"").body_text();
            assert_refusal(&call());
            assert!(!stored().contains("saved"), "a refused action leaves no write: {}", stored());
            let r = call();
            assert_eq!(r.status, 200, "the key is free again: {}", r.body_text());
            assert!(stored().contains("saved"), "{}", stored());
        }
        Scenario::LateHook => {
            let (_host, port) = serving(dir, case, isolated, &[]);
            let r = request(port, "GET", "/act/sc:slow", &[], b"");
            assert_eq!((r.status, r.json()["restact_code"].as_str()), (504, Some("timeout")), "{}", r.body_text());
            let (status, body) = get(port, "/act/sc:read");
            assert_eq!(status, 200, "the server still serves: {body}");
        }
        Scenario::FailingHook => {
            let (_host, port) = serving(dir, case, isolated, &[]);
            for what in ["an error", "a panic"] {
                let r = request(port, "GET", "/act/sc:read", &[], b"");
                assert_eq!(
                    (r.status, r.json()["restact_code"].as_str()),
                    (500, Some("internal")),
                    "{what}: {}",
                    r.body_text()
                );
            }
            let r = request(port, "GET", "/act/sc:read", &[], b"");
            assert_eq!(r.status, 200, "the server still serves: {}", r.body_text());
        }
        Scenario::Preparations => {
            let Some(runner) = js_runner() else { return };
            let (_host, port) = site(dir, case, isolated, &runner, &[]);
            let echo = "function invoke(i){ return i; }";
            for route in ["pr/replace:f", "pr/bytes:f", "pr/refused:f", "pr/allowed:f"] {
                deploy(port, route, "kind=function", echo);
            }
            let call = |route: &str| as_user(port, "alice", "GET", &format!("/act/{route}?input=original"), &[], "");
            let r = call("pr/replace:f");
            assert_eq!(r.status, 200, "{}", r.body_text());
            assert!(r.body_text().contains("replaced") && !r.body_text().contains("original"), "{}", r.body_text());
            assert_refusal(&call("pr/bytes:f"));
            assert_refusal(&call("pr/refused:f"));
            assert_eq!(call("pr/allowed:f").status, 200, "the control of the predicate");
        }
        Scenario::PreparationReadsTheTreesWrite => {
            let Some(runner) = js_runner() else { return };
            let (_host, port) = site(dir, case, isolated, &runner, &[]);
            let r = as_user(port, "alice", "PUT", "/act/prep-doc/one", &[], &json!({"word": "before"}).to_string());
            assert_eq!(r.status, 201, "{}", r.body_text());
            deploy(port, "prep/kid:f", "kind=function", "function invoke(i){ return i; }");
            deploy(
                port,
                "prep/parent:h",
                "kind=action&calls=prep/kid:f",
                r#"function invoke(i){ obj.setAt("prep-doc/one", "word", "after"); return compose("prep/kid:f"); }"#,
            );
            let r = as_user(port, "alice", "GET", "/act/prep/kid:f", &[], "");
            assert!(r.body_text().contains("before"), "the control: {} {}", r.status, r.body_text());
            let r = as_user(port, "alice", "POST", "/act/prep/parent:h", &[], "{}");
            assert_eq!(r.status, 200, "{}", r.body_text());
            assert!(r.body_text().contains("after"), "the preparation reads the parent's write: {}", r.body_text());
        }
        Scenario::WebhookSender => {
            let Some(runner) = js_runner() else { return };
            let (_host, port) = site(dir, case, isolated, &runner, &[]);
            webhook_verb(port, "wh/s:v", "s", &handle("", "JSON.stringify({anonymous: caller.isAnonymous()})"));
            let r = deliver(port, "wh/s:v", Some("bob"), r#"{"n":1}"#);
            assert_eq!(r.status, 200, "the check sees the sender: {}", r.body_text());
            assert_eq!(r.json()["anonymous"], true, "the frame stays anonymous: {}", r.body_text());
            assert_refusal(&deliver(port, "wh/s:v", None, r#"{"n":2}"#));
        }
        Scenario::JudgedAtItsOwnAddress => {
            let Some(runner) = js_runner() else { return };
            let (_host, port) = site(dir, case, isolated, &runner, &[]);
            deploy(port, "kid/a:f", "kind=function", &answers("ok"));
            deploy(
                port,
                "top/a:f",
                "kind=function&calls=kid/a:f",
                "function invoke(i){ return compose(\"kid/a:f\"); }",
            );
            deploy(port, "hk/{id}:onCreate", "kind=action", &answers("ok"));
            let seen = || std::fs::read_to_string(dir.join("seen")).unwrap_or_default();
            let r = as_user(port, "bob", "GET", "/act/top/a:f", &[], "");
            assert_eq!(r.status, 200, "{}", r.body_text());
            assert_eq!(seen(), "kid/a:f bob\ntop/a:f bob\n", "the child is judged at its own address");
            let open = json!({"$policy": {"read": ["public"], "write": ["owner"], "delete": ["owner"]}}).to_string();
            let r = as_user(port, "bob", "PUT", "/act/hk/one", &[], &open);
            assert_eq!(r.status, 201, "{}", r.body_text());
            assert!(seen().contains("hk/one:onCreate alice\n"), "the hook's check sees the registrant: {}", seen());
            // A hook a verb's own write fires runs beside that verb, so under isolation in the worker.
            deploy(port, "hk/{id}:onChange", "kind=action", &answers("ok"));
            let write =
                r#"function invoke(i){ obj.setAt("hk/one", "word", "after"); return JSON.stringify("wrote"); }"#;
            deploy(port, "wr/a:h", "kind=action", write);
            let r = as_user(port, "bob", "POST", "/act/wr/a:h", &[], "{}");
            assert_eq!(r.status, 200, "{}", r.body_text());
            assert!(seen().contains("hk/one:onChange alice\n"), "judged as the registrant's: {}", seen());
            let r = as_user(port, "bob", "GET", "/act/hk/one", &[], "");
            assert!(r.body_text().contains("after"), "the write is served: {}", r.body_text());
        }
        Scenario::RelativeLocation => {
            let Some(runner) = js_runner() else { return };
            let (_host, port) = site(dir, case, isolated, &runner, &[]);
            let query = "kind=action&http=true&request_query=q";
            // Both resolve against the request's target, whose query a worker is not shown.
            for (route, sent, served) in
                [("loc/f:make", "#f", "/act/loc/f:make?q=kumquat#f"), ("loc/q:make", "?z=1", "/act/loc/q:make?z=1")]
            {
                let script = format!(
                    "function handle(i){{ return {{status: 201, headers: {{Location: '{sent}'}}, body: '\"ok\"'}}; }}"
                );
                deploy(port, route, query, &script);
                let r = as_user(port, "bob", "POST", &format!("/act/{route}?q=kumquat"), &[], "{}");
                assert_eq!(r.status, 201, "{route}: {}", r.body_text());
                let got = r.head.lines().find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("location").then(|| value.trim().to_string())
                });
                assert_eq!(got.as_deref(), Some(served), "{route}");
                let seen = std::fs::read_to_string(dir.join("located")).unwrap_or_default();
                assert_eq!(seen.lines().last(), Some(served), "{route}: the check sees what is served");
            }
        }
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
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if isolated {
        // Off, so the worker may write the marker outside its data directory.
        cmd.env("RESTACT_ISOLATION", "process").env("RESTACT_WORKER_CONFINEMENT", "off");
    }
    // What names the compile cache this host shares with the other suites'.
    for key in ["RESTACT_COMPILE_CACHE_DIR", "XDG_CACHE_HOME", "HOME"] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

/// Spawn the host of `cmd` under the first-compile lock, which the caller holds until the host serves or exits.
fn spawn_host(mut cmd: Command) -> (KillOnDrop, shared_compile_cache::FirstCompile) {
    // Only what the command itself sets: the host does not see this process's runner variables.
    let runner = cmd.get_envs().find(|(k, _)| *k == "RESTACT_JS_RUNNER_WASM").and_then(|(_, v)| v);
    let runners: Vec<_> = runner.map(|p| ("javascript", p.into())).into_iter().collect();
    let warm = shared_compile_cache::first_compile_lock(&cmd, &runners);
    (cmd.spawn_owned().expect("spawn the host"), warm)
}

/// Start the host and wait for it to serve.
fn serving(dir: &Path, case: &str, isolated: bool, env: &[(&str, &str)]) -> (KillOnDrop, u16) {
    let (mut child, warm) = spawn_host(command(dir, case, "127.0.0.1:0", isolated, env));
    let (out, _t1) = bound_port::spawn_reader(child.stdout.take().unwrap());
    let (err, _t2) = bound_port::spawn_reader(child.stderr.take().unwrap());
    let port = bound_port::wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    warm.warmed(&String::from_utf8_lossy(&out.lock().unwrap()));
    (child, port)
}

/// Run a host that must not stay up: its exit status and everything it printed. It is given a port this
/// process holds, so a host that got as far as binding says so instead of its own refusal.
fn exits(dir: &Path, case: &str, isolated: bool, env: &[(&str, &str)]) -> (ExitStatus, String) {
    let held = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let bind = held.local_addr().unwrap().to_string();
    let (mut child, warm) = spawn_host(command(dir, case, &bind, isolated, env));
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
    drop(warm);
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
        Cell::IsolatedBoots => {
            serving(dir, case, true, &[]);
        }
        Cell::Run { scenario, isolated } => scenario_run(dir, case, *scenario, *isolated),
        Cell::HeldPortStopsAValidHost => {
            let (status, text) = exits(dir, case, false, &[]);
            assert!(!status.success(), "{text}");
            assert!(text.contains("in use"), "the control: a host that reaches the bind fails on it: {text}");
        }
        Cell::Refuses { isolated, says } => {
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
