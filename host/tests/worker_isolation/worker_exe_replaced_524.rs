//! An isolating host runs its workers from its own running image, so an upgrade that replaces or removes the file on
//! disk never puts another build under it.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::bound_port;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::require_artifact;

struct Host {
    child: KillOnDrop,
    port: u16,
    exe: PathBuf,
    log: PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn js_runner() -> Option<PathBuf> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM").map(PathBuf::from).unwrap_or_else(|_| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
    });
    if !p.exists() {
        require_artifact::missing(require_artifact::Artifact::Js, "js_runner.wasm");
        return None;
    }
    Some(p)
}

/// An isolating host started from its own link to the binary, with one verb deployed and answering.
fn start() -> Option<Host> {
    let runner = js_runner()?;
    let built = Path::new(env!("CARGO_BIN_EXE_restactd"));
    // The binary's own filesystem, so it is linked and not copied. Cargo makes the directory only when it compiles
    // the test.
    std::fs::create_dir_all(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let td = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let exe = td.path().join("restactd");
    std::fs::hard_link(built, &exe).unwrap();
    let log = td.path().join("host.log");
    let mut child = Command::new(&exe)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATA_DIR", td.path().join("data"))
        .env("RESTACT_COMPILE_CACHE_DIR", td.path().join("cc"))
        .env("RESTACT_ISOLATION", "process")
        .env("RESTACT_WORKER_CONFINEMENT", "best-effort")
        .env("RESTACT_JS_RUNNER_WASM", runner)
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn_owned()
        .expect("spawn restactd");
    let (stdout, _reader) = bound_port::spawn_reader(child.stdout.take().unwrap());
    let port = bound_port::wait_for_bound_port_logged(&mut child, &stdout, &log, Duration::from_secs(60));
    let h = Host { child, port, exe, log, _dir: td };
    let deploy = "/act/modules?verb=swap/1:echo&kind=action&lang=text/javascript&wall_ms=30000";
    let (code, body) = post(port, deploy, "function invoke(i){ return 'ran:' + i; }");
    assert_eq!(code, 201, "deploy: {body}; log: {}", h.log());
    h.answers("before the file changes");
    Some(h)
}

impl Host {
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn answers(&self, when: &str) {
        let (code, body) = post(self.port, "/act/swap/1:echo", "hi");
        assert_eq!((code, body.as_str()), (200, "ran:hi"), "{when}; log: {}", self.log());
    }
}

fn post(port: u16, path: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost:{port}\r\nContent-Type: text/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let code = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (code, out.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default())
}

fn a_replaced_binary_never_runs_as_a_worker() {
    let Some(h) = start() else { return };
    // Installed the way a package manager does it: a new file renamed over the old one.
    let next = h.exe.with_extension("new");
    std::fs::copy("/bin/false", &next).unwrap();
    std::fs::rename(&next, &h.exe).unwrap();
    h.answers("after another program took the file's place");
}

fn a_removed_binary_still_serves_isolated_calls() {
    let Some(h) = start() else { return };
    std::fs::remove_file(&h.exe).unwrap();
    h.answers("after the file was removed");
}

#[test]
fn worker_exe_replaced_524_batch_01() {
    batch!(a_replaced_binary_never_runs_as_a_worker, a_removed_binary_still_serves_isolated_calls,);
}
