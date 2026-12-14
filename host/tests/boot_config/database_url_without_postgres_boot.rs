//! restact#477 - `RESTACT_DATABASE_URL` set on a binary built WITHOUT the `postgres`
//! feature must REFUSE boot. Falling back to the filesystem or memory store would
//! run an operator who asked for the shared active-active store as N isolated
//! nodes that silently disagree.
//!
//! Spawns the REAL `restactd` binary, like `config_fail_closed_boot.rs`. Compiled
//! only when the `postgres` feature is off; the postgres build has its own
//! connect-failure refusal.
//!
//! Run with `cargo test -p restactd --test boot_config -- database_url_without_postgres_boot::`.

#![cfg(not(feature = "postgres"))]
use crate::private_tempdir;

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Log = Arc<Mutex<Vec<u8>>>;

fn drain(mut stream: impl Read + Send + 'static) -> (Log, std::thread::JoinHandle<()>) {
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => log2.lock().expect("log").extend_from_slice(&buf[..n]),
            }
        }
    });
    (log, h)
}

fn text(log: &Log) -> String {
    String::from_utf8_lossy(&log.lock().expect("log")).into_owned()
}

fn spawn(data: Option<&std::path::Path>, url: &str) -> Child {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    c.env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_DATABASE_URL", url)
        // Unreachable on purpose: only the refusal may explain the exit, never a connect error.
        .env_remove("RESTACT_PG_ALLOW_PLAINTEXT");
    match data {
        Some(d) => c.env("RESTACT_DATA_DIR", d),
        None => c.env_remove("RESTACT_DATA_DIR"),
    };
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn restactd")
}

fn assert_refuses(with_data_dir: bool) {
    let dir = private_tempdir::private_tempdir();
    let mut child = spawn(
        with_data_dir.then(|| dir.path()),
        "postgres://restact:pw@127.0.0.1:1/restact?sslmode=require",
    );
    let (stdout, r1) = drain(child.stdout.take().expect("piped stdout"));
    let (stderr, r2) = drain(child.stderr.take().expect("piped stderr"));
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut status = None;
    while Instant::now() < deadline {
        if let Ok(Some(st)) = child.try_wait() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if status.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    let _ = r1.join();
    let _ = r2.join();
    let (out, err) = (text(&stdout), text(&stderr));
    let all = format!("{out}\n{err}");
    let status = status.unwrap_or_else(|| {
        panic!("RESTACT_DATABASE_URL without the postgres feature must refuse boot, not serve;\n{all}")
    });
    assert!(!status.success(), "must exit non-zero;\n{all}");
    assert!(all.contains("RESTACT_DATABASE_URL"), "message must name the variable;\n{all}");
    assert!(
        all.contains("postgres") && (all.contains("docker-build-pg") || all.contains("--features postgres")),
        "message must name the PostgreSQL build (make docker-build-pg or --features postgres);\n{all}"
    );
    // No degraded boot: the store line of the fallback must never print.
    assert!(!out.contains("store: filesystem"), "must not fall back to the filesystem store;\n{all}");
}

fn database_url_on_a_build_without_postgres_refuses_boot() {
    assert_refuses(false);
}

fn database_url_wins_over_data_dir_so_it_still_refuses() {
    // RESTACT_DATA_DIR is the tempting fallback; it must not make the boot succeed.
    assert_refuses(true);
}

#[test]
fn database_url_without_postgres_boot_batch_01() {
    batch!(
        database_url_on_a_build_without_postgres_refuses_boot,
        database_url_wins_over_data_dir_so_it_still_refuses,
    );
}
