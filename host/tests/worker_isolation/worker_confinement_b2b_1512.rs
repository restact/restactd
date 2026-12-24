//! A real host under `RESTACT_ISOLATION=process` with the worker confinement wired in (ADR-0177).
//!
//! What these pin, from outside the host:
//! - a verb still reads and writes its object under `required`;
//! - the worker applies its plan to itself, single-threaded, and a confined worker cannot read what the
//!   parent can (a 0600 canary, the parent's `environ`, the compile-cache key, the server binary), while an
//!   `off` worker can (so the probe is real);
//! - a worker that cannot confine refuses to serve and the verb does not run;
//! - a worker carries the same `oom_score_adj` preference as the compile child (a confined worker cannot write it).
//!
//! Two debug-build seams carry the observations a black box cannot make (a release build must ignore both):
//!
//! - `RESTACT_TEST_CONFINEMENT_UNAVAILABLE=worker-apply` makes `ConfinePlan::apply` fail inside a real worker
//!   while the boot probe still passes.
//! - `RESTACT_TEST_WORKER_PROBE=<path>[:<path>...]` makes a worker, right after it applied (or skipped) its
//!   plan and before it reads the request, print to stderr one line per fact:
//!   - `worker confinement probe: threads=<n>`, the thread count of the process;
//!   - `worker confinement probe: oom_score_adj=<n>`;
//!   - `worker confinement probe: seccomp=<n>`, the `Seccomp:` mode of `/proc/self/status`;
//!   - `worker confinement probe: fds=<n>,<n>...`, the open descriptor numbers;
//!   - `worker confinement probe: new_process=allowed|denied`, from starting a process in a directory that does not
//!     exist, and `exec=allowed|denied`, from an exec of a program that does not exist (another error prints its kind);
//!   - `worker confinement probe: read <path>: allowed|denied` for each path; the token `PARENT_ENVIRON` stands for
//!     `/proc/<ppid>/environ` and is printed as written.
//!
//! Two more debug-only lines, under the same `RESTACT_TEST_WORKER_PROBE` gate (the server forwards the variable to
//! the child, whose environment is otherwise empty, and makes the line reach the server's stderr), each printed as
//! the child's first act, before it reads its request:
//!   - `compile child confinement probe: fds=<n>,<n>...`, from the compile child (one per compile, and one per
//!     boot probe of the compile child);
//!   - `boot probe child confinement probe: fds=<n>,<n>...`, from the confinement boot probe child.
//!
//! Needs the JS runner and a Landlock kernel; each test skips with a printed reason without them
//! (`RESTACT_REQUIRE_JS=1` turns a missing runner into a failure). The in-process compile cell needs no Landlock.

use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;
use crate::require_artifact;
use crate::shared_compile_cache;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VAR: &str = "RESTACT_WORKER_CONFINEMENT";
const SEAM: &str = "RESTACT_TEST_CONFINEMENT_UNAVAILABLE";
const PROBE: &str = "RESTACT_TEST_WORKER_PROBE";
const LINE: &str = "worker confinement probe: ";

fn js_runner_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("RESTACT_JS_RUNNER_WASM") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let default = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    default.exists().then_some(default)
}

fn landlock_here() -> bool {
    // Asks the kernel, as the host's own probe does, rather than reading securityfs, which a container rarely mounts.
    use landlock::{Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, ABI};
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V1))
        .is_ok()
}

/// The runner path, or `None` after printing why the test skips.
fn prerequisites() -> Option<PathBuf> {
    if !landlock_here() {
        eprintln!("SKIP: the kernel does not support Landlock");
        return None;
    }
    artifacts()
}

/// The runner path alone, for a cell that confines nothing (the in-process executor), or `None` after printing why.
fn artifacts() -> Option<PathBuf> {
    match js_runner_path() {
        Some(p) => Some(p),
        None => {
            let msg = "JS runner is missing; run scripts/build-js-runner.sh or set RESTACT_JS_RUNNER_WASM";
            if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                panic!("RESTACT_REQUIRE_JS=1 but {msg}");
            }
            eprintln!("SKIP: {msg}");
            None
        }
    }
}

fn text(log: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&log.lock().unwrap()).into_owned()
}

fn http() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into()
}

fn status_body(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> (u16, String) {
    match r {
        Ok(resp) => {
            let status = resp.status().as_u16();
            (status, resp.into_body().read_to_string().unwrap_or_default())
        }
        Err(e) => panic!("request failed to get a status: {e}"),
    }
}

struct Host {
    child: KillOnDrop,
    base: String,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Host {
    fn stderr(&self) -> String {
        text(&self.stderr)
    }
    fn get(&self, path: &str) -> (u16, String) {
        status_body(
            http()
                .get(&format!("{}{path}", self.base))
                .config()
                .timeout_global(Some(Duration::from_secs(30)))
                .build()
                .call(),
        )
    }
    fn post(&self, path: &str, body: &str) -> (u16, String) {
        status_body(
            http()
                .post(&format!("{}{path}", self.base))
                .config()
                .timeout_global(Some(Duration::from_secs(60)))
                .build()
                .send(body),
        )
    }
    fn deploy_wasm(&self, verb: &str, kind: &str, wasm: &[u8]) -> u16 {
        let url = format!("{}/act/modules?verb={verb}&kind={kind}&wall_ms=30000", self.base);
        status_body(
            http()
                .post(&url)
                .header("Content-Type", "application/wasm")
                .config()
                .timeout_global(Some(Duration::from_secs(120)))
                .build()
                .send(wasm),
        )
        .0
    }
    /// Waits (bounded at 30 s) for the server to log `marker`. The server's stderr and a child's inherited stderr are
    /// one pipe, so every line logged before `marker` is in the log once it is.
    fn wait_for_marker(&self, marker: &str) {
        let end = Instant::now() + Duration::from_secs(30);
        while !self.stderr().lines().any(|l| l.contains(marker)) {
            assert!(Instant::now() < end, "the server never logged `{marker}`: {}", self.stderr());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    /// The `fds=` values of every line a child printed under `prefix` after the first `marker` line, once at least
    /// `n` have arrived (bounded at 15 s).
    fn fds_lines_after(&self, marker: &str, prefix: &str, n: usize) -> Vec<String> {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            let log = self.stderr();
            let after = log.lines().skip_while(|l| !l.contains(marker)).skip(1);
            let l: Vec<String> =
                after.filter_map(|l| l.split_once(prefix).map(|(_, r)| r.trim().to_string())).collect();
            if l.len() >= n || Instant::now() > end {
                return l;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    /// The `fds=` values of every line printed under `prefix` before the first `marker` line, as logged so far.
    fn fds_lines_before(&self, marker: &str, prefix: &str) -> Vec<String> {
        let log = self.stderr();
        let before = log.lines().take_while(|l| !l.contains(marker));
        before.filter_map(|l| l.split_once(prefix).map(|(_, r)| r.trim().to_string())).collect()
    }
    /// The `fds=` values of every line a child printed under `prefix`, once at least `n` have arrived.
    fn fds_lines(&self, prefix: &str, n: usize) -> Vec<String> {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            let l: Vec<String> =
                self.stderr().lines().filter_map(|l| l.split_once(prefix).map(|(_, r)| r.trim().to_string())).collect();
            if l.len() >= n || Instant::now() > end {
                return l;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn deploy_js(&self, verb: &str, src: &str) -> u16 {
        let url = format!("{}/act/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000", self.base);
        status_body(
            http()
                .post(&url)
                .header("Content-Type", "text/javascript")
                .config()
                .timeout_global(Some(Duration::from_secs(60)))
                .build()
                .send(src),
        )
        .0
    }
    /// Probe lines the workers printed so far, without the prefix.
    fn probe_lines(&self) -> Vec<String> {
        self.stderr().lines().filter_map(|l| l.split_once(LINE).map(|(_, r)| r.trim().to_string())).collect()
    }
    /// The probe lines once at least `n` have arrived (the worker has exited by the time its reply is read,
    /// but the stderr reader thread can lag it).
    fn probe_lines_at_least(&self, n: usize) -> Vec<String> {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let l = self.probe_lines();
            if l.len() >= n || Instant::now() > end {
                return l;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn boot(dir: &Path, runner: &Path, env: &[(&str, &str)]) -> Host {
    boot_with(dir, runner, env, false)
}

/// `clean_fds` starts the host through bash with every descriptor from 3 up closed, so a descriptor the test
/// harness's own parent leaked (a CI runner's or `flock`'s lock file) is not mistaken for one the host passed to
/// its workers. The glob lists the shell's open descriptors; the `-e` test skips the one the glob itself held to
/// read the directory, which is already closed by the time the loop runs. Bash is named because `exec 149>&-`
/// needs it: dash, the `sh` of Debian and Ubuntu, takes only one digit before a redirection and runs `149` as a
/// command. Doing this without a shell needs `pre_exec`, which is `unsafe`.
const CLOSE_FDS: &str = r#"for f in /proc/$$/fd/*; do n=${f##*/}; if [ "$n" -gt 2 ] && [ -e "/proc/$$/fd/$n" ]; then eval "exec $n>&-"; fi; done; exec "$0""#;

fn boot_with(dir: &Path, runner: &Path, env: &[(&str, &str)], clean_fds: bool) -> Host {
    boot_holding(dir, runner, env, clean_fds, None)
}

/// `held` is a file the host is started holding open as descriptor 3 without close-on-exec, the way a supervisor
/// hands a socket or a lock file to the process it starts. It implies `clean_fds`.
fn boot_holding(dir: &Path, runner: &Path, env: &[(&str, &str)], clean_fds: bool, held: Option<&Path>) -> Host {
    let exe = env!("CARGO_BIN_EXE_restactd");
    let mut cmd = if let Some(file) = held {
        let mut c = Command::new("bash");
        c.args(["-c", &CLOSE_FDS.replace(r#"exec "$0""#, r#"exec 3<>"$1"; exec "$0""#), exe]).arg(file);
        c
    } else if clean_fds {
        let mut c = Command::new("bash");
        c.args(["-c", CLOSE_FDS, exe]);
        c
    } else {
        Command::new(exe)
    };
    cmd.env("RESTACT_BIND", "127.0.0.1:0")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove(VAR)
        .env_remove(SEAM)
        .env_remove(PROBE)
        // The boot marker is an info-level line, so an inherited filter that hides it must not reach the host.
        .env_remove("RESTACT_LOG")
        .env("RESTACT_DATA_DIR", dir)
        .env("RESTACT_ISOLATION", "process")
        .env("RESTACT_JS_RUNNER_WASM", runner)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        // An empty value unsets, so a cell can ask for the in-process executor.
        if v.is_empty() {
            cmd.env_remove(k);
        } else {
            cmd.env(k, v);
        }
    }
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    // Owned by a `Host` from the spawn on, so any panic after it (a reader thread that cannot start included)
    // kills and reaps the server instead of leaking it.
    let mut host =
        Host { child: cmd.spawn_owned().expect("spawn restactd"), base: String::new(), stderr: Arc::default() };
    let (stdout, mut out_reader) = drained::spawn_reader(host.child.stdout.take().unwrap());
    let (stderr, mut err_reader) = drained::spawn_reader(host.child.stderr.take().unwrap());
    host.stderr = stderr.clone();
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(line) = text(&stdout).lines().find(|l| l.starts_with("REST:ACT host on http://")) {
            let port: u16 = line.rsplit(':').next().unwrap().parse().unwrap();
            let base = format!("http://127.0.0.1:{port}");
            let h = Instant::now() + Duration::from_secs(30);
            while !http()
                .get(&format!("{base}/healthz"))
                .config()
                .timeout_global(Some(Duration::from_secs(5)))
                .build()
                .call()
                .is_ok_and(|r| r.status().is_success())
            {
                assert!(Instant::now() < h, "booted host never became healthy");
                std::thread::sleep(Duration::from_millis(30));
            }
            warm.warmed(&text(&stdout));
            host.base = base;
            return host;
        }
        if let Some(st) = host.child.try_wait().unwrap() {
            drained::finish(&mut out_reader, &stdout, "stdout");
            drained::finish(&mut err_reader, &stderr, "stderr");
            panic!("host exited ({st}) instead of booting:\n{}", text(&stderr));
        }
        assert!(Instant::now() < end, "restactd neither booted nor exited in 60s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

const BUMP: &str =
    r#"function invoke(i){ var n = parseInt(obj.get("n")||"0",10)+1; obj.set("n", String(n)); return String(n); }"#;

fn canary_in_its_own_dir() -> (tempfile::TempDir, PathBuf) {
    let d = private_tempdir::private_tempdir();
    let c = d.path().join("canary");
    std::fs::write(&c, b"secret").unwrap();
    std::fs::set_permissions(&c, std::fs::Permissions::from_mode(0o600)).unwrap();
    (d, c)
}

fn fact(lines: &[String], key: &str) -> String {
    lines
        .iter()
        .find_map(|l| l.strip_prefix(key))
        .unwrap_or_else(|| panic!("no probe line starting {key:?}; got {lines:?}"))
        .trim()
        .to_string()
}

/// A verb reads and writes its object through a confined worker; the second bump reads what the first wrote.
fn a_verb_reads_and_writes_its_object_through_a_confined_worker() {
    let Some(runner) = prerequisites() else { return };
    let d = private_tempdir::private_tempdir();
    let h = boot(d.path(), &runner, &[(VAR, "required")]);
    assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201);
    assert_eq!(h.post("/act/ctr/1:bump", "x"), (200, "1".into()));
    assert_eq!(h.post("/act/ctr/1:bump", "x"), (200, "2".into()), "the second worker read the first one's write");
    let (code, body) = h.get("/act/ctr/1");
    assert_eq!(code, 200);
    assert!(body.contains("\"n\""), "the parent reads what the workers wrote: {body}");
}

/// The confinement is real: the same worker probe reads the canary and the parent's environ when `off`, and
/// neither when `required`. The `off` run proves the seam fires, so a renamed seam cannot pass vacuously.
fn a_confined_worker_cannot_read_a_canary_or_the_parents_environ_that_an_unconfined_one_can() {
    let Some(runner) = prerequisites() else { return };
    let (_cd, canary) = canary_in_its_own_dir();
    let run = |mode: &str| -> Vec<String> {
        let d = private_tempdir::private_tempdir();
        let probe = format!("{}:PARENT_ENVIRON", canary.display());
        // Dumpable, so the parent's environ is readable to an unconfined worker: the confinement alone is what denies it.
        let h = boot(d.path(), &runner, &[(VAR, mode), (PROBE, &probe), ("RESTACT_PARENT_DUMPABLE", "1")]);
        assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201);
        assert_eq!(h.post("/act/ctr/1:bump", "x").0, 200, "{}", h.stderr());
        h.probe_lines_at_least(8).into_iter().filter(|l| l.starts_with("read ")).collect()
    };
    let off = run("off");
    assert_eq!(off.len(), 2, "an off worker still prints the probe (so the seam is live): {off:?}");
    assert!(
        off.iter().all(|l| l.ends_with(": allowed")),
        "baseline: an unconfined worker reads the canary and the parent's environ: {off:?}"
    );
    let req = run("required");
    assert_eq!(req.len(), 2, "{req:?}");
    assert!(
        req.iter().all(|l| l.ends_with(": denied")),
        "a confined worker reads neither the canary nor the parent's environ: {req:?}"
    );
}

/// The plan is applied before any thread exists: the worker's thread count at that point is 1.
fn the_worker_applies_its_plan_while_single_threaded() {
    let Some(runner) = prerequisites() else { return };
    let d = private_tempdir::private_tempdir();
    let h = boot(d.path(), &runner, &[(VAR, "required"), (PROBE, "/dev/null")]);
    assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201);
    assert_eq!(h.post("/act/ctr/1:bump", "x").0, 200, "{}", h.stderr());
    let lines = h.probe_lines_at_least(3);
    assert_eq!(
        fact(&lines, "threads="),
        "1",
        "a thread started before the domain would keep no restriction: {lines:?}"
    );
}

/// A worker that cannot apply its plan under `required` refuses to serve. The caller gets an error, the verb
/// never runs (its write is absent) and the worker says why on stderr; a control host with no seam serves.
fn a_worker_that_cannot_confine_refuses_to_serve_and_the_verb_does_not_run() {
    let Some(runner) = prerequisites() else { return };
    let d = private_tempdir::private_tempdir();
    let h = boot(d.path(), &runner, &[(VAR, "required"), (SEAM, "worker-apply")]);
    assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201);
    let (code, body) = h.post("/act/ctr/1:bump", "x");
    assert!(!(200..300).contains(&code), "the request must not succeed unconfined, got {code}: {body}");
    let (_, obj) = h.get("/act/ctr/1");
    assert!(!obj.contains("\"n\""), "the verb ran despite the refused confinement: {obj}");
    let end = Instant::now() + Duration::from_secs(10);
    while !h.stderr().contains(VAR) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(h.stderr().contains(VAR), "the worker's refusal names {VAR}; stderr: {}", h.stderr());

    let d2 = private_tempdir::private_tempdir();
    let ok = boot(d2.path(), &runner, &[(VAR, "required")]);
    assert_eq!(ok.deploy_js("ctr/1:bump", BUMP), 201);
    assert_eq!(ok.post("/act/ctr/1:bump", "x").0, 200, "control: without the seam the same request serves");
}

/// A worker carries the same preference as the compile child (1000). It writes the value itself, first thing,
/// before it turns non-dumpable and before its domain applies; afterwards it cannot write it.
fn a_confined_worker_carries_the_oom_score_adj_preference() {
    let Some(runner) = prerequisites() else { return };
    let d = private_tempdir::private_tempdir();
    let h = boot(d.path(), &runner, &[(VAR, "required"), (PROBE, "/dev/null")]);
    assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201);
    assert_eq!(h.post("/act/ctr/1:bump", "x").0, 200, "{}", h.stderr());
    let lines = h.probe_lines_at_least(3);
    assert_eq!(fact(&lines, "oom_score_adj="), "1000", "{lines:?}");
}

/// The socket filter is on in a real worker (seccomp mode 2) and off when confinement is `off`.
fn a_confined_worker_runs_under_the_socket_filter() {
    let Some(runner) = prerequisites() else { return };
    let mode_of = |mode: &str| -> String {
        let d = private_tempdir::private_tempdir();
        let h = boot(d.path(), &runner, &[(VAR, mode), (PROBE, "/dev/null")]);
        assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201);
        assert_eq!(h.post("/act/ctr/1:bump", "x").0, 200, "{}", h.stderr());
        fact(&h.probe_lines_at_least(3), "seccomp=")
    };
    assert_eq!(mode_of("off"), "0", "control: an unconfined worker has no filter (and the seam is live)");
    assert_eq!(mode_of("required"), "2", "a confined worker has the socket filter installed");
}

/// A real worker can neither start a process nor become another program, and its verb still runs, on threads it
/// starts after the filter.
fn a_confined_worker_can_start_no_process_and_no_program() {
    let Some(runner) = prerequisites() else { return };
    let facts = |mode: &str| -> (String, String) {
        let d = private_tempdir::private_tempdir();
        let h = boot(d.path(), &runner, &[(VAR, mode), (PROBE, "/dev/null")]);
        assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201);
        assert_eq!(h.post("/act/ctr/1:bump", "x"), (200, "1".into()), "{}", h.stderr());
        let lines = h.probe_lines_at_least(7);
        (fact(&lines, "new_process="), fact(&lines, "exec="))
    };
    assert_eq!(facts("off"), ("allowed".into(), "allowed".into()), "control: an unconfined worker can try both");
    assert_eq!(facts("required"), ("denied".into(), "denied".into()));
}

/// With the filter unavailable, `best-effort` still applies Landlock: the worker serves, reads no canary, and has no filter.
fn best_effort_without_the_filter_still_confines_the_filesystem() {
    let Some(runner) = prerequisites() else { return };
    let (_cd, canary) = canary_in_its_own_dir();
    let d = private_tempdir::private_tempdir();
    let probe = canary.display().to_string();
    let h = boot(d.path(), &runner, &[(VAR, "best-effort"), (SEAM, "seccomp"), (PROBE, &probe)]);
    assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201);
    assert_eq!(h.post("/act/ctr/1:bump", "x").0, 200, "{}", h.stderr());
    let lines = h.probe_lines_at_least(7);
    assert_eq!(fact(&lines, "seccomp="), "0", "{lines:?}");
    assert!(
        lines.iter().any(|l| l.starts_with("read ") && l.ends_with(": denied")),
        "Landlock still applies: {lines:?}"
    );
}

/// A confined worker holds only stdin, stdout and stderr. Close-on-exec on every other descriptor the server holds
/// (the data-directory lock above all) is what keeps an escaped worker from releasing or reusing them.
fn a_confined_worker_holds_only_the_three_standard_descriptors() {
    let Some(runner) = prerequisites() else { return };
    let d = private_tempdir::private_tempdir();
    let h = boot_with(d.path(), &runner, &[(VAR, "required"), (PROBE, "/dev/null")], true);
    assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201);
    assert_eq!(h.post("/act/ctr/1:bump", "x").0, 200, "{}", h.stderr());
    let lines = h.probe_lines_at_least(4);
    assert_eq!(fact(&lines, "fds="), "0,1,2", "a worker inherited a descriptor from the server: {lines:?}");
}

/// Runs the bump verb once with the probe reading `path` and returns the `read` line for it, under `mode`.
/// `cache` puts the compile cache in a directory of its own, which the worker is not meant to reach.
fn probe_read(runner: &Path, mode: &str, cache: Option<&Path>, path: &str) -> String {
    let d = private_tempdir::private_tempdir();
    let cc = cache.map(|c| c.display().to_string());
    let mut env: Vec<(&str, &str)> = vec![(VAR, mode), (PROBE, path)];
    if let Some(cc) = &cc {
        env.push(("RESTACT_COMPILE_CACHE_DIR", cc));
    }
    let h = boot(d.path(), runner, &env);
    assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201, "{}", h.stderr());
    assert_eq!(h.post("/act/ctr/1:bump", "x").0, 200, "{}", h.stderr());
    let want = format!("read {path}: ");
    h.probe_lines_at_least(7)
        .into_iter()
        .find(|l| l.starts_with(&want))
        .unwrap_or_else(|| panic!("no probe line for {path}: {}", h.stderr()))
}

/// The parent alone holds the compile-cache key: a confined worker cannot read the file, while an unconfined one
/// can (so the probe really reads it and the key file exists).
fn a_confined_worker_cannot_read_the_compile_cache_key() {
    let Some(runner) = prerequisites() else { return };
    let cc_dir = private_tempdir::private_tempdir();
    let cc = cc_dir.path().join("cc");
    let key = cc.join("key").display().to_string();
    let off = probe_read(&runner, "off", Some(&cc), &key);
    assert!(cc.join("key").is_file(), "the host wrote its key under the cache root");
    assert_eq!(off, format!("read {key}: allowed"), "baseline: an unconfined worker reads the key");
    let req = probe_read(&runner, "required", Some(&cc), &key);
    assert_eq!(req, format!("read {key}: denied"), "a confined worker must not read the compile-cache key");
}

/// A compiled entry the host wrote under `cc` (`<cc>/v1/<fingerprint prefix>/<sha>.cwasm`): a first host runs a verb
/// so the runner's entry exists, and the path is then probed by a second one over the same cache root.
fn an_entry_under(runner: &Path, cc: &Path) -> PathBuf {
    let d = private_tempdir::private_tempdir();
    let cc_s = cc.display().to_string();
    let h = boot(d.path(), runner, &[(VAR, "off"), ("RESTACT_COMPILE_CACHE_DIR", &cc_s)]);
    assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201, "{}", h.stderr());
    assert_eq!(h.post("/act/ctr/1:bump", "x").0, 200, "{}", h.stderr());
    drop(h);
    let v1 = cc.join("v1");
    for fp in std::fs::read_dir(&v1).unwrap_or_else(|e| panic!("no {}: {e}", v1.display())).flatten() {
        for f in std::fs::read_dir(fp.path()).into_iter().flatten().flatten() {
            if f.path().extension().is_some_and(|e| e == "cwasm") && f.path().is_file() {
                return f.path();
            }
        }
    }
    panic!("the host wrote no `.cwasm` entry under {}", v1.display());
}

/// A verb whose component a confined worker must ask the parent for, because the worker can read nothing under the
/// cache root: the JS runner is that component. The verb still runs (twice, so the second sees the first's write),
/// and the key and a real entry file stay unreadable (ADR-0180). The entry file, not the root directory, is probed:
/// opening a directory for reading fails whatever the confinement says. An unconfined worker reads the same entry,
/// so a denial is the confinement's.
fn a_demo_verb_runs_under_isolation_over_the_artifact_query() {
    let Some(runner) = prerequisites() else { return };
    let cc_dir = private_tempdir::private_tempdir();
    let cc = cc_dir.path().join("cc");
    let cc_s = cc.display().to_string();
    let entry = an_entry_under(&runner, &cc).display().to_string();
    let key = cc.join("key").display().to_string();
    for (mode, path, want) in [("off", &entry, "allowed"), ("required", &key, "denied"), ("required", &entry, "denied")]
    {
        let d = private_tempdir::private_tempdir();
        let h = boot(d.path(), &runner, &[(VAR, mode), (PROBE, path), ("RESTACT_COMPILE_CACHE_DIR", &cc_s)]);
        assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201, "{}", h.stderr());
        assert_eq!(h.post("/act/ctr/1:bump", "x"), (200, "1".into()), "{}", h.stderr());
        assert_eq!(h.post("/act/ctr/1:bump", "x"), (200, "2".into()), "{}", h.stderr());
        let prefix = format!("read {path}: ");
        let line = h
            .probe_lines_at_least(7)
            .into_iter()
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_else(|| panic!("no probe line for {path}: {}", h.stderr()));
        assert_eq!(
            line,
            format!("{prefix}{want}"),
            "[{mode}] a worker that gets its components from the parent needs no right to the cache"
        );
    }
}

/// A worker spawns nothing, so it holds no right to read or run the host binary.
fn a_confined_worker_cannot_read_the_host_binary() {
    let Some(runner) = prerequisites() else { return };
    // no-first-compile-lock: the path is read as data, nothing is spawned from it
    let exe = env!("CARGO_BIN_EXE_restactd");
    let off = probe_read(&runner, "off", None, exe);
    assert_eq!(off, format!("read {exe}: allowed"), "baseline: an unconfined worker reads the binary");
    let req = probe_read(&runner, "required", None, exe);
    assert_eq!(req, format!("read {exe}: denied"), "a confined worker must not read the host binary");
}

// ---- descriptors the server was started holding (restactd#1638) ----

const WORKER_FDS: &str = "worker confinement probe: fds=";
const COMPILE_FDS: &str = "compile child confinement probe: fds=";
const BOOT_PROBE_FDS: &str = "boot probe child confinement probe: fds=";
/// Logged after every compile the boot makes (the runners', in a child), before the boot line, so a compile-child
/// line after it is a deploy's.
const BOOT_COMPILES_DONE: &str = "loaded components: up to";

fn word_count() -> Option<Vec<u8>> {
    let rel = "examples/word-count/target/wasm32-wasip1/release/word_count.wasm";
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // A linked worktree builds nothing under examples/, so fall back to the main checkout's.
    [manifest.join("..").join(rel), manifest.join("../../../..").join(rel)]
        .into_iter()
        .find(|p| p.exists())
        .map(|p| std::fs::read(p).unwrap())
}

/// A FIFO the host will hold as descriptor 3 (opened read-write), in a directory of its own. A FIFO, because the
/// server under isolation is not dumpable and its `/proc/<pid>/fd` cannot be read: whether it still holds the
/// descriptor shows instead in whether a non-blocking write-open of the FIFO finds a reader.
fn held_file() -> (tempfile::TempDir, PathBuf) {
    let d = private_tempdir::private_tempdir();
    let f = d.path().join("held-by-the-supervisor");
    assert!(Command::new("mkfifo").arg(&f).status().unwrap().success(), "mkfifo failed");
    (d, f)
}

/// The intercept fired and the server really holds the FIFO as descriptor 3: its read-write open is the only reader,
/// so a non-blocking write-open fails with ENXIO once the server closed it. Marking close-on-exec must not close it.
fn assert_server_holds_fd3(_h: &Host, held: &Path) {
    use std::os::unix::fs::OpenOptionsExt;
    let w = std::fs::OpenOptions::new().write(true).custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32).open(held);
    assert!(w.is_ok(), "the server does not hold descriptor 3 ({:?}); the cell tests nothing", w.err());
}

/// A worker started by a server that holds descriptor 3 still gets only stdio.
fn a_worker_does_not_inherit_a_descriptor_the_server_was_started_with() {
    let Some(runner) = prerequisites() else { return };
    let (_hd, held) = held_file();
    let d = private_tempdir::private_tempdir();
    let h = boot_holding(d.path(), &runner, &[(VAR, "required"), (PROBE, "/dev/null")], true, Some(&held));
    assert_eq!(h.deploy_js("ctr/1:bump", BUMP), 201);
    assert_eq!(h.post("/act/ctr/1:bump", "x").0, 200, "{}", h.stderr());
    let lines = h.fds_lines(WORKER_FDS, 1);
    assert_eq!(lines, ["0,1,2"], "a worker inherited the server's descriptor 3: {lines:?}");
    assert_server_holds_fd3(&h, &held);
}

/// The compile child of a deploy gets only stdio, in both executor modes.
fn compile_child_gets_only_stdio(env: &[(&str, &str)], confined: bool) {
    let Some(runner) = (if confined { prerequisites() } else { artifacts() }) else { return };
    let Some(wasm) = word_count() else {
        require_artifact::missing(require_artifact::Artifact::Demo, "word_count.wasm");
        return;
    };
    let (_hd, held) = held_file();
    let d = private_tempdir::private_tempdir();
    // An empty cache of its own, so the deploy compiles in a child instead of finding a sealed entry.
    let cache = private_tempdir::private_tempdir();
    let mut full = vec![(PROBE, "/dev/null"), ("RESTACT_COMPILE_CACHE_DIR", cache.path().to_str().unwrap())];
    full.extend_from_slice(env);
    let h = boot_holding(d.path(), &runner, &full, true, Some(&held));
    h.wait_for_marker(BOOT_COMPILES_DONE);
    // The marker sits after the boot's compile children (the ceiling probes and the runner compiles), so their lines
    // are already logged and a line after it can only be the deploy's.
    assert!(
        !h.fds_lines_before(BOOT_COMPILES_DONE, COMPILE_FDS).is_empty(),
        "no boot compile child printed `{COMPILE_FDS}` before the marker: {}",
        h.stderr()
    );
    assert!(
        h.fds_lines_after(BOOT_COMPILES_DONE, COMPILE_FDS, 0).is_empty(),
        "a compile child printed after the marker before any deploy: {}",
        h.stderr()
    );
    assert_eq!(h.deploy_wasm("tally:wordCount", "function", &wasm), 201, "{}", h.stderr());
    let deploy = h.fds_lines_after(BOOT_COMPILES_DONE, COMPILE_FDS, 1);
    assert!(
        !deploy.is_empty(),
        "the deploy's compile child printed no `{COMPILE_FDS}` line after boot (is the probe line wired?): {}",
        h.stderr()
    );
    // The boot's own children and the deploy's alike.
    let lines = h.fds_lines(COMPILE_FDS, 0);
    assert!(lines.iter().all(|l| l == "0,1,2"), "a compile child inherited the server's descriptor 3: {lines:?}");
    assert_server_holds_fd3(&h, &held);
}

fn a_compile_child_does_not_inherit_a_descriptor_the_server_was_started_with_under_isolation() {
    compile_child_gets_only_stdio(&[(VAR, "required"), ("RESTACT_ISOLATION", "process")], true);
}

/// The compile child also runs in-process (every compile is in a child, ADR-0164), so the refusal is not
/// limited to isolation.
fn a_compile_child_does_not_inherit_a_descriptor_the_server_was_started_with_in_process() {
    compile_child_gets_only_stdio(&[("RESTACT_ISOLATION", "")], false);
}

/// The confinement boot probe child runs at boot under isolation with a confinement mode other than `off`.
fn the_boot_probe_child_does_not_inherit_a_descriptor_the_server_was_started_with() {
    let Some(runner) = prerequisites() else { return };
    let (_hd, held) = held_file();
    let d = private_tempdir::private_tempdir();
    let h = boot_holding(d.path(), &runner, &[(VAR, "required"), (PROBE, "/dev/null")], true, Some(&held));
    let lines = h.fds_lines(BOOT_PROBE_FDS, 1);
    assert_eq!(
        lines,
        ["0,1,2"],
        "the boot probe child inherited the server's descriptor 3 (or printed no line): {}",
        h.stderr()
    );
    assert_server_holds_fd3(&h, &held);
}

#[test]
fn worker_confinement_b2b_1512_batch_01() {
    batch!(
        a_verb_reads_and_writes_its_object_through_a_confined_worker,
        a_confined_worker_cannot_read_a_canary_or_the_parents_environ_that_an_unconfined_one_can,
        the_worker_applies_its_plan_while_single_threaded,
    );
}

#[test]
fn worker_confinement_b2b_1512_batch_02() {
    batch!(
        a_worker_that_cannot_confine_refuses_to_serve_and_the_verb_does_not_run,
        a_confined_worker_carries_the_oom_score_adj_preference,
        a_confined_worker_runs_under_the_socket_filter,
        a_confined_worker_can_start_no_process_and_no_program,
    );
}

#[test]
fn worker_confinement_b2b_1512_batch_03() {
    batch!(
        best_effort_without_the_filter_still_confines_the_filesystem,
        a_confined_worker_holds_only_the_three_standard_descriptors,
        a_confined_worker_cannot_read_the_compile_cache_key,
    );
}

#[test]
fn worker_confinement_b2b_1512_batch_04() {
    batch!(
        a_demo_verb_runs_under_isolation_over_the_artifact_query,
        a_confined_worker_cannot_read_the_host_binary,
        a_worker_does_not_inherit_a_descriptor_the_server_was_started_with,
    );
}

#[test]
fn worker_confinement_b2b_1512_batch_05() {
    batch!(
        a_compile_child_does_not_inherit_a_descriptor_the_server_was_started_with_under_isolation,
        a_compile_child_does_not_inherit_a_descriptor_the_server_was_started_with_in_process,
        the_boot_probe_child_does_not_inherit_a_descriptor_the_server_was_started_with,
    );
}
