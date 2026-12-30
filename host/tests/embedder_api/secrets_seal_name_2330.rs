//! `seal` is an ordinary verb name (ADR-0087), so an embedder's own native verb of that name boots beside the server's
//! secrets. The test re-executes itself as the embedding host.
//!
//! Run with `umask 022 && cargo test -p restactd --test embedder_api -- secrets_seal_name_2330::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::bound_port::wait_for_bound_port;
use crate::{drained, shared_compile_cache};
use restactd::{HostBuilder, NativeVerbSpec, Policy, VerbKind};

/// The child half: not a test unless `SEAL_CHILD_ROUTE` is set.
#[test]
fn host_child() {
    let Ok(route) = std::env::var("SEAL_CHILD_ROUTE") else {
        return;
    };
    let host = HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd")).register_native_verb(
        route,
        NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice")),
        Arc::new(|_| Ok(Vec::new())),
    );
    restactd::run(host).expect("host run");
}

type Log = Arc<Mutex<Vec<u8>>>;

fn text(l: &Log) -> String {
    String::from_utf8_lossy(&l.lock().unwrap()).into_owned()
}

fn spawn_child(route: &str, dir: &std::path::Path) -> (KillOnDrop, shared_compile_cache::FirstCompile) {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "secrets_seal_name_2330::host_child", "--nocapture", "--test-threads=1"])
        .env("SEAL_CHILD_ROUTE", route)
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_JWT_SECRET", "seal-name-2330-secret-padding-32-bytes")
        .env("RESTACT_SECRETS_URL", format!("file:{}", dir.join("secrets.json").display()))
        .env_remove("RESTACT_SECRETS_MOUNT")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_ISOLATION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    (cmd.spawn_owned().expect("spawn child host"), warm)
}

/// At a path that looks like a secret's, at another and at the root.
fn an_embedders_seal_boots_where_the_host_keeps_secrets() {
    for route in ["ws/{ws}/secrets/{name}:seal", "notes/{n}:seal", ":seal"] {
        let dir = crate::private_tempdir::private_tempdir();
        let (mut child, warm) = spawn_child(route, dir.path());
        let (out, _out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
        let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().unwrap());
        let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
        warm.warmed(&text(&out));
        let _ = child.kill();
        let _ = child.wait();
        drained::finish(&mut err_reader, &err, "stderr");
        assert_ne!(port, 0, "{route}");
        assert!(text(&out).contains("secrets: file backend"), "{route}: the host kept no secrets:\n{}", text(&out));
    }
}

#[test]
fn secrets_seal_name_2330_batch_01() {
    batch!(an_embedders_seal_boots_where_the_host_keeps_secrets,);
}
