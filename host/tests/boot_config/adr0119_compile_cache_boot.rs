//! ADR-0119 D2, D3, D6 -- the stock `restactd` binary's boot behaviour for the compile cache.
//! Spawns the REAL binary (`CARGO_BIN_EXE_restactd`), like `adr0109_delegation_switch_boot.rs`.
//!
//! - an operator key file that is missing or the wrong size refuses boot (D3), naming the variable;
//! - a cache root that fails the D2 checks does NOT stop the host: it serves with the disk cache off
//!   and says so on stderr (an optimization must not become a denial-of-service lever);
//! - no `HOME`/`XDG_CACHE_HOME` and no `RESTACT_COMPILE_CACHE_DIR`: in process it boots, warns once and names
//!   the variable that fixes it; under process isolation the cache is the compile hand-off, so boot is refused;
//! - a healthy boot with the JS runner present writes sealed entries under the configured root and
//!   never lets `$HOME/.config/wasmtime/config.toml` redirect compiled code (D1);
//! - the boot sweep (D6) removes a stale foreign fingerprint directory.
//!
//! Run with `CARGO_BUILD_JOBS=3 cargo test -p restactd --test boot_config -- adr0119_compile_cache_boot::`.

use crate::drained;
use crate::kill_on_drop::SpawnOwned;
use crate::private_tempdir;

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use drained::Log;

/// The six WASI and table caps a parent always hands a worker (the defaults); a worker spawned
/// without them refuses to start.
const WASI_CAP_ENV: [(&str, &str); 6] = [
    ("RESTACT_WASI_MAX_RANDOM_BYTES", "65536"),
    ("RESTACT_WASI_MAX_HANDLES", "10000"),
    ("RESTACT_WASI_MAX_POLL_LIST", "10000"),
    ("RESTACT_WASI_MAX_STREAM_WRITE_BYTES", "65536"),
    ("RESTACT_WASI_MAX_BLOCKING_WRITE_BYTES", "4096"),
    ("RESTACT_WASM_MAX_TABLE_ELEMENTS", "100000"),
];

/// One `request` frame: u32 big-endian length (type byte plus payload), type byte 0, the JSON.
fn request_frame(json: &str) -> Vec<u8> {
    let mut frame = (json.len() as u32 + 1).to_be_bytes().to_vec();
    frame.push(0);
    frame.extend_from_slice(json.as_bytes());
    frame
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().expect("log")).into_owned()
}

use crate::require_artifact;

fn js_runner() -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    p.exists().then_some(p)
}

enum Outcome {
    /// Exited on its own before serving.
    Exited(std::process::ExitStatus, String),
    /// Printed the boot line (is serving); stopped by the harness.
    Served(String),
}

/// Boot with `env`, wait for exit or the boot line (bounded), stop it, return the outcome.
/// `RESTACT_COMPILE_CACHE_*`, `HOME` and `XDG_CACHE_HOME` are cleared first so the developer's
/// own environment never leaks in; `env` sets what the case needs.
fn boot(data: &Path, env: &[(&str, &str)], remove: &[&str], stay_up: Duration) -> Outcome {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data)
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_COMPILE_CACHE_DIR")
        .env_remove("RESTACT_COMPILE_CACHE_KEY_FILE")
        .env_remove("RESTACT_COMPILE_CACHE_MAX_BYTES")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("RESTACT_JS_RUNNER_SHA")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    for k in remove {
        cmd.env_remove(k);
    }
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let (stdout, mut r1) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, mut r2) = drained::spawn_reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(120);
    let outcome = loop {
        if let Ok(Some(st)) = child.try_wait() {
            drained::finish(&mut r1, &stdout, "stdout");
            drained::finish(&mut r2, &stderr, "stderr");
            break Outcome::Exited(st, text(&stderr));
        }
        if text(&stdout).lines().any(|l| l.starts_with("REST:ACT host on http://")) {
            std::thread::sleep(stay_up);
            let _ = child.kill();
            let _ = child.wait();
            drained::finish(&mut r1, &stdout, "stdout");
            drained::finish(&mut r2, &stderr, "stderr");
            break Outcome::Served(text(&stderr));
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("restactd neither served nor exited within the bound; stderr:\n{}", text(&stderr));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    outcome
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

fn cwasm_entries(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(v1) = std::fs::read_dir(root.join("v1")) else { return out };
    for d in v1.flatten() {
        if let Ok(files) = std::fs::read_dir(d.path()) {
            for f in files.flatten() {
                if f.path().extension().is_some_and(|e| e == "cwasm") {
                    out.push(f.path());
                }
            }
        }
    }
    out
}

fn a_missing_or_wrong_sized_operator_key_file_refuses_boot() {
    let tmp = private_tempdir::private_tempdir();
    let cases: Vec<(&str, Option<usize>)> =
        vec![("missing", None), ("31 bytes", Some(31)), ("4097 bytes", Some(4097)), ("empty", Some(0))];
    for (label, size) in cases {
        let data = private_tempdir::private_tempdir();
        let kf = tmp.path().join(format!("key-{}", label.replace(' ', "-")));
        if let Some(n) = size {
            std::fs::write(&kf, vec![0x21u8; n]).unwrap();
        }
        let root = tmp.path().join(format!("cc-{}", label.replace(' ', "-")));
        let o = boot(
            data.path(),
            &[
                ("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap()),
                ("RESTACT_COMPILE_CACHE_KEY_FILE", kf.to_str().unwrap()),
            ],
            &[],
            Duration::from_millis(0),
        );
        match o {
            Outcome::Exited(st, stderr) => {
                assert!(!st.success(), "{label}: must exit non-zero; stderr:\n{stderr}");
                assert!(
                    stderr.contains("RESTACT_COMPILE_CACHE_KEY_FILE"),
                    "{label}: stderr names the variable:\n{stderr}"
                );
            }
            Outcome::Served(stderr) => {
                panic!(
                    "{label}: a bad operator key must refuse boot, not fall back to the default key; stderr:\n{stderr}"
                )
            }
        }
    }
}

fn a_valid_operator_key_file_boots_and_no_default_key_is_written() {
    let tmp = private_tempdir::private_tempdir();
    let data = private_tempdir::private_tempdir();
    let kf = tmp.path().join("operator.key");
    std::fs::write(&kf, vec![0x42u8; 48]).unwrap();
    std::fs::set_permissions(&kf, std::fs::Permissions::from_mode(0o400)).unwrap();
    let root = tmp.path().join("cc");
    let o = boot(
        data.path(),
        &[
            ("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap()),
            ("RESTACT_COMPILE_CACHE_KEY_FILE", kf.to_str().unwrap()),
        ],
        &[],
        Duration::from_millis(200),
    );
    assert!(matches!(o, Outcome::Served(_)), "a valid operator key boots");
    assert!(!root.join("key").exists(), "an operator key means no key file beside the cache");
}

fn a_cache_root_failing_the_ownership_or_mode_checks_does_not_stop_the_host() {
    let tmp = private_tempdir::private_tempdir();
    let root = tmp.path().join("cc");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
    let data = private_tempdir::private_tempdir();
    let o =
        boot(data.path(), &[("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap())], &[], Duration::from_millis(200));
    let Outcome::Served(stderr) = o else { panic!("a planted bad directory must not be able to stop the host") };
    assert!(stderr.to_lowercase().contains("compile cache"), "the host says the disk cache is off and why:\n{stderr}");
    assert!(!root.join("key").exists(), "no key is created inside an untrusted directory");
    assert!(cwasm_entries(&root).is_empty(), "and nothing is written there");
}

fn no_home_or_xdg_warns_in_process_and_refuses_under_isolation() {
    crate::batch::each(&["inprocess", "process"], |isolation| {
        let data = private_tempdir::private_tempdir();
        let mut env: Vec<(&str, &str)> = Vec::new();
        if isolation == "process" {
            env.push(("RESTACT_ISOLATION", "process"));
        }
        let o = boot(data.path(), &env, &["HOME", "XDG_CACHE_HOME"], Duration::from_millis(200));
        // Under process isolation the compile child's cache is the hand-off, so no cache directory refuses boot
        // naming the variable (ADR-0164 D2); in-process the host serves with the cache off.
        let stderr = match (isolation, o) {
            ("process", Outcome::Exited(st, stderr)) => {
                assert!(!st.success(), "[process] boot is refused:\n{stderr}");
                stderr
            }
            ("process", Outcome::Served(stderr)) => panic!("[process] no cache directory must refuse boot:\n{stderr}"),
            (_, Outcome::Served(stderr)) => stderr,
            (_, Outcome::Exited(_, stderr)) => {
                panic!("[{isolation}] no cache directory must not stop the host:\n{stderr}")
            }
        };
        let lc = stderr.to_lowercase();
        let n = lc.matches("compile cache").count();
        assert!(n >= 1, "[{isolation}] boot warns that the compile cache is off:\n{stderr}");
        assert!(
            stderr.contains("RESTACT_COMPILE_CACHE_DIR"),
            "[{isolation}] and names the variable that sets it:\n{stderr}"
        );
    });
}

fn a_healthy_boot_writes_sealed_entries_and_ignores_the_wasmtime_config_file() {
    let Some(runner) = js_runner() else {
        require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
        return;
    };
    let tmp = private_tempdir::private_tempdir();
    let home = tmp.path().join("home");
    let redirect = tmp.path().join("wasmtime-redirect");
    std::fs::create_dir_all(home.join(".config/wasmtime")).unwrap();
    std::fs::write(
        home.join(".config/wasmtime/config.toml"),
        format!("[cache]\nenabled = true\ndirectory = \"{}\"\n", redirect.display()),
    )
    .unwrap();
    let root = tmp.path().join("cc");
    let data = private_tempdir::private_tempdir();
    let o = boot(
        data.path(),
        &[
            ("HOME", home.to_str().unwrap()),
            ("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap()),
            ("RESTACT_JS_RUNNER_WASM", runner.to_str().unwrap()),
        ],
        &[],
        Duration::from_millis(500),
    );
    if let Outcome::Exited(status, stderr) = &o {
        panic!("the host exited ({status}) before serving:\n{stderr}");
    }
    assert!(root.is_dir(), "RESTACT_COMPILE_CACHE_DIR was created at boot: {root:?}");
    assert_eq!(mode(&root), 0o700, "the root is 0700");
    assert_eq!(mode(&root.join("key")), 0o600, "the default key is 0600");
    assert_eq!(std::fs::metadata(root.join("key")).unwrap().len(), 32);
    let entries = cwasm_entries(&root);
    assert!(!entries.is_empty(), "registering the JS runner at boot cached it under {root:?}");
    for e in &entries {
        assert_eq!(mode(e), 0o600, "{e:?}");
    }
    let wt_files = std::fs::read_dir(&redirect).map(|d| d.count()).unwrap_or(0);
    assert_eq!(wt_files, 0, "wasmtime's config-file cache redirection has no effect (D1)");
    assert!(!home.join(".cache/wasmtime").exists(), "and nothing lands in ~/.cache/wasmtime");
}

fn the_boot_sweep_removes_a_stale_foreign_fingerprint_directory() {
    let tmp = private_tempdir::private_tempdir();
    let root = tmp.path().join("cc");
    let stale = root.join("v1/0000000000000000");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let entry = stale.join(format!("{}.cwasm", "ab".repeat(32)));
    std::fs::write(&entry, b"left over from an older wasmtime").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(31 * 86_400);
    std::fs::File::options().write(true).open(&entry).unwrap().set_modified(old).unwrap();
    let fresh = root.join("v1/1111111111111111");
    std::fs::create_dir_all(&fresh).unwrap();
    let fresh_entry = fresh.join(format!("{}.cwasm", "cd".repeat(32)));
    std::fs::write(&fresh_entry, b"recent").unwrap();

    let data = private_tempdir::private_tempdir();
    let o =
        boot(data.path(), &[("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap())], &[], Duration::from_millis(300));
    assert!(matches!(o, Outcome::Served(_)), "boots");
    assert!(!stale.exists(), "the server process sweeps at boot (D6)");
    assert!(fresh_entry.exists(), "a recent foreign directory stays");
}

fn a_worker_process_never_sweeps() {
    // A RESTACT_WORKER child must not run the boot sweep (D6: "the server process, not a worker"), and
    // holds no cache root or key at all (ADR-0180). The root is in its environment anyway, and a REAL
    // request gets it past parsing and builds its executor: a worker that read the variable would sweep.
    use std::io::Write;
    let tmp = private_tempdir::private_tempdir();
    let root = tmp.path().join("cc");
    let stale = root.join("v1/0000000000000000");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let entry = stale.join(format!("{}.cwasm", "ab".repeat(32)));
    std::fs::write(&entry, b"stale").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(40 * 86_400);
    std::fs::File::options().write(true).open(&entry).unwrap().set_modified(old).unwrap();
    let data = private_tempdir::private_tempdir();
    let mut key = [0u8; 32];
    std::fs::File::open("/dev/urandom").unwrap().read_exact(&mut key).unwrap();
    // A worker only LOADS the server's page-token key (ADR-0071 A4); stand in for the server's boot.
    std::fs::create_dir_all(data.path().join("store")).unwrap();
    let pt = data.path().join("store").join("page-token.key");
    std::fs::write(&pt, key).unwrap();
    std::fs::set_permissions(&pt, std::fs::Permissions::from_mode(0o600)).unwrap();
    // Likewise the lock-stripe seed: a worker only loads what the server creates.
    std::fs::create_dir_all(data.path().join("store/locks")).unwrap();
    let ss = data.path().join("store/locks/stripe.key");
    std::fs::write(&ss, key).unwrap();
    std::fs::set_permissions(&ss, std::fs::Permissions::from_mode(0o600)).unwrap();
    let req = serde_json::json!({
        "root": "nosuch:verb", "input_b64": "", "principal": null, "required": null,
        "scopes": [], "roles": [], "groups": [], "claims": {},
        "parent_pid": std::process::id(), "confinement": "skip",
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .env("RESTACT_WORKER", "1")
        .env("RESTACT_QUOTA_OBJECTS", "off")
        .env("RESTACT_QUOTA_STORAGE_BYTES", "off")
        .env("RESTACT_ANCESTRY_GUARD", "off")
        .env("RESTACT_OBJECT_BINDING", "implicit")
        .envs(WASI_CAP_ENV)
        .env("RESTACT_DATA_DIR", data.path())
        .env("RESTACT_COMPILE_CACHE_DIR", &root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_owned()
        .expect("spawn worker");
    child.stdin.take().unwrap().write_all(&request_frame(&req.to_string())).unwrap();
    let (stdout, mut r1) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, mut r2) = drained::spawn_reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the worker did not exit; stderr:\n{}", text(&stderr));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    drained::finish(&mut r1, &stdout, "stdout");
    drained::finish(&mut r2, &stderr, "stderr");
    // stdout is one `reply` frame (type byte 3): a 4-byte length, the type, then the response.
    let raw = stdout.lock().expect("log").clone();
    assert!(
        raw.len() > 5 && raw[4] == 3,
        "the worker answered with a reply frame, proving it ran past parsing; stdout {:?}; stderr:\n{}",
        text(&stdout),
        text(&stderr)
    );
    let resp: serde_json::Value = serde_json::from_slice(&raw[5..])
        .unwrap_or_else(|e| panic!("the reply frame holds a response ({e}); stderr:\n{}", text(&stderr)));
    assert!(resp.get("ok").is_some(), "a WireResponse: {resp}");
    assert!(entry.exists(), "a worker leaves the cache alone");
}

fn a_worker_without_a_stripe_seed_fails_closed_and_mints_none() {
    // The real worker binary only LOADS the lock-stripe seed. With none present it must refuse
    // (a worker that minted its own would lock different files than the server), not answer.
    use std::io::Write;
    let tmp = private_tempdir::private_tempdir();
    let root = tmp.path().join("cc");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let data = private_tempdir::private_tempdir();
    let mut key = [0u8; 32];
    std::fs::File::open("/dev/urandom").unwrap().read_exact(&mut key).unwrap();
    std::fs::create_dir_all(data.path().join("store")).unwrap();
    let pt = data.path().join("store").join("page-token.key");
    std::fs::write(&pt, key).unwrap();
    std::fs::set_permissions(&pt, std::fs::Permissions::from_mode(0o600)).unwrap();
    let req = serde_json::json!({
        "root": "nosuch:verb", "input_b64": "", "principal": null, "required": null,
        "scopes": [], "roles": [], "groups": [], "claims": {},
        "parent_pid": std::process::id(), "confinement": "skip",
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_restactd"))
        .env("RESTACT_WORKER", "1")
        .env("RESTACT_QUOTA_OBJECTS", "off")
        .env("RESTACT_QUOTA_STORAGE_BYTES", "off")
        .env("RESTACT_ANCESTRY_GUARD", "off")
        .env("RESTACT_OBJECT_BINDING", "implicit")
        .envs(WASI_CAP_ENV)
        .env("RESTACT_DATA_DIR", data.path())
        .env_remove("RESTACT_COMPILE_CACHE_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_owned()
        .expect("spawn worker");
    child.stdin.take().unwrap().write_all(&request_frame(&req.to_string())).unwrap();
    let (stdout, mut r1) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, mut r2) = drained::spawn_reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the worker did not exit; stderr:\n{}", text(&stderr));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    drained::finish(&mut r1, &stdout, "stdout");
    drained::finish(&mut r2, &stderr, "stderr");
    assert!(!status.success(), "a worker with no stripe seed must exit non-zero");
    assert!(text(&stdout).is_empty(), "worker stdout carries only a response; got: {}", text(&stdout));
    assert!(text(&stderr).contains("stripe.key"), "stderr must name the seed file:\n{}", text(&stderr));
    assert!(!data.path().join("store/locks/stripe.key").exists(), "a worker never creates the seed");
}

// ------------------------------------------- review findings (restact#323): links and FIFOs

/// Boot with `env`, wait (bounded) for the boot line, then for `/healthz` to answer 200, and kill the
/// child. `Err` says what never happened. The child is always killed, so a hung host fails the test
/// instead of hanging it.
fn serve_and_probe(data: &Path, env: &[(&str, &str)], after_up: impl FnOnce()) -> Result<String, String> {
    use std::io::Write;
    use std::net::TcpStream;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_restactd"));
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", data)
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_COMPILE_CACHE_DIR")
        .env_remove("RESTACT_COMPILE_CACHE_KEY_FILE")
        .env_remove("RESTACT_COMPILE_CACHE_MAX_BYTES")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("XDG_CACHE_HOME")
        .env_remove("RESTACT_JS_RUNNER_SHA")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn_owned().expect("spawn restactd");
    let (stdout, mut r1) = drained::spawn_reader(child.stdout.take().unwrap());
    let (stderr, mut r2) = drained::spawn_reader(child.stderr.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut result: Result<(), String> = Err("no boot line within 30 s (hung or exited early)".into());
    'wait: while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            result = Err(format!("exited before serving: {st}"));
            break;
        }
        let out = text(&stdout);
        if let Some(addr) = out.lines().find_map(|l| l.strip_prefix("REST:ACT host on http://")) {
            let addr = addr.trim().to_string();
            while Instant::now() < deadline {
                if let Ok(mut c) = TcpStream::connect(&addr) {
                    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let _ = c.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
                    let mut body = String::new();
                    let _ = c.read_to_string(&mut body);
                    if body.starts_with("HTTP/1.1 200") {
                        result = Ok(());
                        break 'wait;
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            result = Err("/healthz never answered 200".into());
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if result.is_ok() {
        after_up();
    }
    let _ = child.kill();
    let _ = child.wait();
    drained::finish(&mut r1, &stdout, "stdout");
    drained::finish(&mut r2, &stderr, "stderr");
    result.map(|()| text(&stderr)).map_err(|e| format!("{e}; stderr:\n{}", text(&stderr)))
}

fn a_symlinked_v1_at_boot_never_deletes_outside_the_root() {
    let tmp = private_tempdir::private_tempdir();
    let root = tmp.path().join("cc");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let victim = tmp.path().join("victim");
    let olddir = victim.join("olddir");
    std::fs::create_dir_all(&olddir).unwrap();
    let old_file = olddir.join("old.bin");
    std::fs::write(&old_file, b"precious").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(40 * 86_400);
    std::fs::File::options().write(true).open(&old_file).unwrap().set_modified(old).unwrap();
    std::fs::File::open(&olddir).unwrap().set_modified(old).unwrap();
    let fresh = victim.join("fresh.txt");
    std::fs::write(&fresh, b"precious").unwrap();
    std::os::unix::fs::symlink(&victim, root.join("v1")).unwrap();

    let data = private_tempdir::private_tempdir();
    let r = serve_and_probe(data.path(), &[("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap())], || {});
    r.unwrap_or_else(|e| panic!("a planted v1 link must not stop the host: {e}"));
    // The sweep runs before the boot line, so by now it has had its chance.
    assert!(
        olddir.is_dir() && old_file.is_file(),
        "the old directory behind the v1 link was deleted by the boot sweep"
    );
    assert!(fresh.is_file(), "the fresh file behind the v1 link survives");
}

/// A seed directory under `parent` holding a copy of `demo` and a manifest that deploys it as `demo:run`, so the
/// host compiles exactly that one component at boot (ADR-0193).
fn demo_bundle(parent: &Path, demo: &Path) -> PathBuf {
    let dir = parent.join("seed");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(demo, dir.join("demo.wasm")).unwrap();
    std::fs::write(
        dir.join("restact-seed.json"),
        r#"{"restact_seed":1,"entries":[{"verb":"demo:run","module":"demo.wasm","compose":"allow","object":"allow","event":"allow","llm":"allow"}]}"#,
    )
    .unwrap();
    dir
}

fn a_fifo_at_a_cached_components_entry_path_does_not_hang_boot() {
    use sha2::{Digest, Sha256};
    let demo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/demo/target/wasm32-wasip1/release/demo.wasm");
    let Ok(bytes) = std::fs::read(&demo) else {
        require_artifact::missing(require_artifact::Artifact::Demo, "demo.wasm");
        return;
    };
    let hex: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    let tmp = private_tempdir::private_tempdir();
    let root = tmp.path().join("cc");
    let bundle = demo_bundle(tmp.path(), &demo);
    let env = [
        ("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap().to_string()),
        ("RESTACT_SEED_DIRS", bundle.to_str().unwrap().to_string()),
    ];
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();

    // First boot populates the entry for the demo component.
    let data1 = private_tempdir::private_tempdir();
    let root1 = root.clone();
    let hex1 = hex.clone();
    serve_and_probe(data1.path(), &env, move || {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until
            && !cwasm_entries(&root1).iter().any(|e| e.file_name().is_some_and(|n| *n == *format!("{hex1}.cwasm")))
        {
            std::thread::sleep(Duration::from_millis(100));
        }
    })
    .expect("a healthy boot");
    let entry = cwasm_entries(&root)
        .into_iter()
        .find(|e| e.file_name().is_some_and(|n| *n == *format!("{hex}.cwasm")))
        .expect("the demo component was cached by the first boot (the precondition of this test)");

    // Replace it with a FIFO: loading must reject it, not block on open().
    std::fs::remove_file(&entry).unwrap();
    let st = Command::new("mkfifo").arg(&entry).status().expect("mkfifo");
    assert!(st.success());
    let data2 = private_tempdir::private_tempdir();
    let r = serve_and_probe(data2.path(), &env, || {});
    if let Err(e) = &r {
        // Unblock a stuck reader so nothing outlives the test.
        let _ = std::fs::OpenOptions::new().read(true).write(true).open(&entry);
        panic!("a FIFO in the cache must not stop or hang the host: {e}");
    }
}

// ------------------------------------------- re-review R1 (restact#323): a deep tree at boot

/// Removes a possibly very deep tree on drop. `rm -r` walks with descriptors; `remove_dir_all`
/// (and tempfile's drop) recurse and would overflow.
struct DeepTree(PathBuf);
impl Drop for DeepTree {
    fn drop(&mut self) {
        let _ = Command::new("rm").arg("-rf").arg(&self.0).status();
    }
}

/// Up to `levels` nested directories named `a` below `top`, built with `mkdirat` on a held handle
/// (a plain path would exceed PATH_MAX). Stops at the first `ENAMETOOLONG` (AppArmor caps the
/// depth in a confined container; see `DEPTH_FLOOR`) and returns the number of levels built.
fn deep_chain(top: &Path, levels: usize) -> usize {
    use rustix::fs::{mkdirat, openat, Mode, OFlags, CWD};
    use rustix::io::Errno;
    let flags = OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut cur = openat(CWD, top, flags, Mode::empty()).expect("open the chain's top");
    for built in 0..levels {
        match mkdirat(&cur, "a", Mode::RWXU) {
            Ok(()) => {}
            Err(Errno::NAMETOOLONG) => return built,
            Err(e) => panic!("mkdirat at level {built}: {e}"),
        }
        cur = openat(&cur, "a", flags, Mode::empty()).expect("open the new level");
    }
    levels
}

/// The least depth the boot test accepts. AppArmor path mediation (Docker's and containerd's
/// default profile) resolves the full path into a buffer of about 8 KiB, so a confined container
/// refuses a chain deeper than about 4,090 one-character levels (ENAMETOOLONG), whatever the
/// filesystem. Every confined runner reaches 2,000. This test shows a deep planted tree does not
/// stop boot; the no-recursion proof is the small-stack test
/// `compile_cache_tests::the_sweep_never_recurses_into_a_deep_tree_in_a_stale_fingerprint_dir`.
const DEPTH_FLOOR: usize = 2_000;

#[test]
fn a_very_deep_tree_in_a_stale_fingerprint_dir_does_not_crash_boot() {
    // Required behaviour: the sweep never recurses into subdirectories of a fingerprint dir (the
    // cache never creates any). It unlinks the non-directory entries, removes the dir if that
    // empties it, and otherwise leaves the subdirectory and logs it. A deep chain (up to 60,000
    // levels) must not stop or crash boot.
    //
    // The chain stops at the first ENAMETOOLONG (see DEPTH_FLOOR) and must reach the floor.
    let tmp = private_tempdir::private_tempdir();
    let root = tmp.path().join("cc");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stale = root.join("v1/0000000000000000");
    std::fs::create_dir_all(&stale).unwrap();
    let _guard = DeepTree(root.clone());
    let leftover = stale.join(format!("{}.cwasm", "ab".repeat(32)));
    std::fs::write(&leftover, b"left over").unwrap();
    std::fs::create_dir(stale.join("a")).unwrap();
    let depth = deep_chain(&stale.join("a"), 60_000);
    assert!(
        depth >= DEPTH_FLOOR,
        "the chain stopped at {depth} levels, below the {DEPTH_FLOOR}-level floor every confined runner reaches"
    );
    let old = std::time::SystemTime::now() - Duration::from_secs(40 * 86_400);
    std::fs::File::options().write(true).open(&leftover).unwrap().set_modified(old).unwrap();
    std::fs::File::open(stale.join("a")).unwrap().set_modified(old).unwrap();
    std::fs::File::open(&stale).unwrap().set_modified(old).unwrap();

    let data = private_tempdir::private_tempdir();
    let r = serve_and_probe(data.path(), &[("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap())], || {});
    r.unwrap_or_else(|e| panic!("a deep planted tree must not stop or crash the host: {e}"));
    assert!(!leftover.exists(), "the sweep still unlinked the regular files of the stale directory");
    assert!(stale.join("a").is_dir(), "a subdirectory is left alone (and logged), never recursed into");
}

// ------------------------- third review (restact#323): the refusal is logged at WARN, once

fn a_refused_cache_write_is_logged_once_at_warn_level() {
    // The in-process tests pin the refusal with the `refused_writes` counter; the log level is
    // pinned here, where stderr belongs to a separate process (capturing it in the test binary is
    // racy). A symlinked v1 refuses the demo component's write.
    let demo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/demo/target/wasm32-wasip1/release/demo.wasm");
    if !demo.exists() {
        require_artifact::missing(require_artifact::Artifact::Demo, "demo.wasm");
        return;
    }
    let tmp = private_tempdir::private_tempdir();
    let root = tmp.path().join("cc");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let victim = tmp.path().join("victim");
    std::fs::create_dir(&victim).unwrap();
    std::os::unix::fs::symlink(&victim, root.join("v1")).unwrap();
    let data = private_tempdir::private_tempdir();
    let bundle = demo_bundle(tmp.path(), &demo);
    let stderr = serve_and_probe(
        data.path(),
        &[("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap()), ("RESTACT_SEED_DIRS", bundle.to_str().unwrap())],
        || {},
    )
    .unwrap_or_else(|e| panic!("a planted v1 link must not stop the host: {e}"));
    let lines: Vec<&str> = stderr.lines().filter(|l| l.contains("not cached")).collect();
    assert_eq!(lines.len(), 1, "exactly one 'not cached' line for the demo component:\n{stderr}");
    // The host's stderr format carries no level name; its warn convention is the "warning: " message
    // prefix (the info line is plain "compile cache: <root>"), and a debug line would not show at all.
    assert!(
        lines[0].starts_with("warning: compile cache entry "),
        "a warn-convention line naming the cache: {}",
        lines[0]
    );
    assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 0, "nothing was created behind the link");
}

/// Cold-start bound. A host with an EMPTY compile cache compiles its bootstrap components before
/// it prints the boot line (from `host/`, where this test runs, only the JS runner resolves).
/// The black-box harnesses wait 30s for that line and start many hosts at once, each with its own
/// cold cache, so what is bounded here is CONCURRENT cold boots: every host must print its line
/// within 25s. The root `Cargo.toml`'s `[profile.dev.package.*]` overrides keep Cranelift
/// optimized in debug builds; `adr0119_compile_cache_static` pins them deterministically. Each
/// host gets a fresh `HOME` and cache dir, so no ambient state warms it.
fn concurrent_cold_cache_hosts_each_boot_within_the_harness_bound() {
    const HOSTS: usize = 4;
    let Some(runner) = js_runner() else {
        require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
        return;
    };
    let tmp = private_tempdir::private_tempdir();
    let start = Arc::new(std::sync::Barrier::new(HOSTS));
    let handles: Vec<_> = (0..HOSTS)
        .map(|i| {
            let home = tmp.path().join(format!("home{i}"));
            let root = tmp.path().join(format!("cold-cache{i}"));
            let data = tmp.path().join(format!("data{i}"));
            for d in [&home, &data] {
                std::fs::create_dir_all(d).unwrap();
            }
            let runner = runner.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                let t0 = Instant::now();
                let o = boot(
                    &data,
                    &[
                        ("HOME", home.to_str().unwrap()),
                        ("RESTACT_COMPILE_CACHE_DIR", root.to_str().unwrap()),
                        ("RESTACT_JS_RUNNER_WASM", runner.to_str().unwrap()),
                    ],
                    &[],
                    Duration::from_millis(0),
                );
                (o, t0.elapsed())
            })
        })
        .collect();
    // Join every thread before unwrapping any, so one failed boot cannot leave the others unjoined.
    let joined: Vec<_> = handles.into_iter().map(|h| h.join()).collect();
    let results: Vec<_> = joined.into_iter().map(|r| r.expect("a cold-boot thread panicked")).collect();
    eprintln!("cold boot times: {:?}", results.iter().map(|r| r.1).collect::<Vec<_>>());
    for (outcome, took) in results {
        if let Outcome::Exited(status, stderr) = &outcome {
            panic!("a cold-cache host exited ({status}) before serving:\n{stderr}");
        }
        assert!(
            took < Duration::from_secs(25),
            "a cold-cache boot took {took:?} with {HOSTS} at once; the harnesses wait 30s"
        );
    }
}

#[test]
fn adr0119_compile_cache_boot_batch_01() {
    batch!(
        a_missing_or_wrong_sized_operator_key_file_refuses_boot,
        a_valid_operator_key_file_boots_and_no_default_key_is_written,
        a_cache_root_failing_the_ownership_or_mode_checks_does_not_stop_the_host,
        no_home_or_xdg_warns_in_process_and_refuses_under_isolation,
    );
}

#[test]
fn adr0119_compile_cache_boot_batch_02() {
    batch!(
        a_healthy_boot_writes_sealed_entries_and_ignores_the_wasmtime_config_file,
        the_boot_sweep_removes_a_stale_foreign_fingerprint_directory,
        a_worker_process_never_sweeps,
        a_worker_without_a_stripe_seed_fails_closed_and_mints_none,
    );
}

#[test]
fn adr0119_compile_cache_boot_batch_03() {
    batch!(
        a_symlinked_v1_at_boot_never_deletes_outside_the_root,
        a_fifo_at_a_cached_components_entry_path_does_not_hang_boot,
        a_refused_cache_write_is_logged_once_at_warn_level,
    );
}

#[test]
fn adr0119_compile_cache_boot_batch_04() {
    batch!(concurrent_cold_cache_hosts_each_boot_within_the_harness_bound,);
}
