//! A seed meets the data plane's `inherit` rule: `true` on a host without folder rules refuses the boot, naming the
//! variable.

use crate::bound_port::wait_for_bound_port;
use crate::drained;
use crate::kill_on_drop::{KillOnDrop, SpawnOwned};
use crate::private_tempdir;
use crate::shared_compile_cache;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const VARIABLE: &str = "RESTACT_POLICY_INHERITANCE";

fn spawn(
    data: &std::path::Path,
    seed: &std::path::Path,
    rules_on: bool,
) -> (KillOnDrop, shared_compile_cache::FirstCompile) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_restactd"));
    for v in [
        VARIABLE,
        "RESTACT_GOVERNED_CREATION",
        "RESTACT_JWT_SECRET",
        "RESTACT_TRUSTED_IDENTITY_HEADER",
        "RESTACT_OIDC_ISSUER",
        "RESTACT_DATABASE_URL",
        "RESTACT_ISOLATION",
    ] {
        c.env_remove(v);
    }
    c.env("RESTACT_BIND", "127.0.0.1:0").env("RESTACT_DATA_DIR", data).env("RESTACT_SEED_DIRS", seed);
    if rules_on {
        c.env(VARIABLE, "1");
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let warm = shared_compile_cache::first_compile_lock(&c, &shared_compile_cache::env_runners(&c));
    (c.spawn_owned().expect("spawn restactd"), warm)
}

/// A seed directory holding one object whose `$policy` carries `inherit`.
fn seed_with(inherit: &str) -> tempfile::TempDir {
    let dir = private_tempdir::private_tempdir();
    let policy = format!(r#"{{"read":["public"],"inherit":{inherit}}}"#);
    let entry = format!(r#"{{"object":"seeded/o","members":{{"$policy":{policy}}}}}"#);
    let manifest = format!(r#"{{"restact_seed":1,"entries":[{entry}]}}"#);
    std::fs::write(dir.path().join("restact-seed.json"), manifest).expect("write the manifest");
    dir
}

fn boots(inherit: &str, rules_on: bool) {
    let (data, seed) = (private_tempdir::private_tempdir(), seed_with(inherit));
    let (mut child, warm) = spawn(data.path(), seed.path(), rules_on);
    let (out, _out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
    let (err, _err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
    // Panics with both logs when the host exits instead.
    wait_for_bound_port(&mut child, &out, &err, Duration::from_secs(60));
    warm.warmed(&String::from_utf8_lossy(&out.lock().expect("log")));
}

fn a_seed_that_hands_read_down_or_marks_a_governed_folder_boots() {
    boots("false", false);
    boots("true", true);
    boots(r#"["read"]"#, false);
}

fn a_seeded_true_without_folder_rules_refuses_boot_and_names_the_variable() {
    let (data, seed) = (private_tempdir::private_tempdir(), seed_with("true"));
    let (mut child, _warm) = spawn(data.path(), seed.path(), false);
    let (out, mut out_reader) = drained::spawn_reader(child.stdout.take().expect("stdout"));
    let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().expect("stderr"));
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        let served = String::from_utf8_lossy(&out.lock().expect("log")).contains("REST:ACT host on http://");
        assert!(!served, "the host served a seed it must refuse");
        assert!(Instant::now() < deadline, "the host neither refused nor served");
        std::thread::sleep(Duration::from_millis(50));
    };
    drained::finish(&mut out_reader, &out, "stdout");
    drained::finish(&mut err_reader, &err, "stderr");
    let stderr = String::from_utf8_lossy(&err.lock().expect("log")).into_owned();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(VARIABLE), "the refusal names the variable: {stderr}");
}

#[test]
fn seed_inherit_form_boot_batch_01() {
    batch!(
        a_seed_that_hands_read_down_or_marks_a_governed_folder_boots,
        a_seeded_true_without_folder_rules_refuses_boot_and_names_the_variable,
    );
}
