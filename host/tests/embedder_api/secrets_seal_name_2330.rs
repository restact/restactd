//! While a secrets mount is set the verb name `seal` is the server's (ADR-0087), so an embedder's own native verb of
//! that name stops the boot. The test re-executes itself as the embedding host.
//!
//! Run with `umask 022 && cargo test -p restactd --test embedder_api -- secrets_seal_name_2330::`.

use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

const MOUNT: &str = "ws/{ws}/secrets/{name}";

fn spawn_child(route: &str, mount: bool, dir: &std::path::Path) -> (KillOnDrop, shared_compile_cache::FirstCompile) {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "secrets_seal_name_2330::host_child", "--nocapture", "--test-threads=1"])
        .env("SEAL_CHILD_ROUTE", route)
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_JWT_SECRET", "seal-name-2330-secret-padding-32-bytes")
        .env_remove("RESTACT_SECRETS_URL")
        .env_remove("RESTACT_SECRETS_MOUNT")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_ISOLATION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if mount {
        cmd.env("RESTACT_SECRETS_URL", format!("file:{}", dir.join("secrets.json").display()))
            .env("RESTACT_SECRETS_MOUNT", MOUNT);
    }
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    (cmd.spawn_owned().expect("spawn child host"), warm)
}

/// On the mount, off it and at the root: the boot fails naming the verb and the setting.
fn an_embedders_seal_refuses_the_boot_under_a_mount() {
    for route in ["ws/{ws}/secrets/{name}:seal", "notes/{n}:seal", ":seal"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut child, _first_compile) = spawn_child(route, true, dir.path());
        let (out, mut out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
        let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().unwrap());
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut status = None;
        while Instant::now() < deadline {
            if let Ok(Some(st)) = child.try_wait() {
                status = Some(st);
                break;
            }
            if text(&out).contains("REST:ACT host on http://") {
                break;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        if status.is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
        drained::finish(&mut out_reader, &out, "stdout");
        drained::finish(&mut err_reader, &err, "stderr");
        let (o, e) = (text(&out), text(&err));
        let st = status.unwrap_or_else(|| panic!("{route}: the host booted; stdout:\n{o}\nstderr:\n{e}"));
        assert!(!st.success(), "{route}: exit status {st}; stderr:\n{e}");
        // The registry renders a parameter as `{id}`; either spelling names the verb.
        let rendered = route.replace("{ws}", "{id}").replace("{name}", "{id}").replace("{n}", "{id}");
        assert!(
            e.lines().any(|l| {
                l.contains("fatal:")
                    && (l.contains(route) || l.contains(&rendered))
                    && l.contains("RESTACT_SECRETS_MOUNT")
            }),
            "{route}: want a `fatal:` line naming the verb and RESTACT_SECRETS_MOUNT; stderr:\n{e}"
        );
    }
}

fn an_embedders_seal_is_accepted_without_a_mount() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut child, warm) = spawn_child("notes/{n}:seal", false, dir.path());
    let (out, _out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    let port = wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(90));
    warm.warmed(&text(&out));
    let _ = child.kill();
    let _ = child.wait();
    drained::finish(&mut err_reader, &err, "stderr");
    assert_ne!(port, 0);
}

#[test]
fn secrets_seal_name_2330_batch_01() {
    batch!(an_embedders_seal_refuses_the_boot_under_a_mount, an_embedders_seal_is_accepted_without_a_mount,);
}
