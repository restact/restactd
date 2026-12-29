//! `HostBuilder::require_script_tier` refuses the boot when the tier's runner does not register, alone and together
//! with `RESTACT_REQUIRE_SCRIPT_TIERS`. The test re-executes itself as the embedding host.
//!
//! Run with `umask 022 && cargo test -p restactd --test embedder_api -- require_script_tier_2181::`.

use crate::drained;
use crate::kill_on_drop::SpawnOwned;
use crate::shared_compile_cache;
use restactd::{HostBuilder, ScriptTier};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The child half: not a test unless `TIER_CHILD` names the tiers the program requires.
#[test]
fn host_child() {
    let Ok(tiers) = std::env::var("TIER_CHILD") else {
        return;
    };
    let mut host = HostBuilder::new().compile_child_exe(env!("CARGO_BIN_EXE_restactd"));
    for t in tiers.split(',').filter(|t| !t.is_empty()) {
        host = host.require_script_tier(match t {
            "js" => ScriptTier::JavaScript,
            "python" => ScriptTier::Python,
            other => panic!("unknown tier {other}"),
        });
    }
    match restactd::run(host) {
        Ok(()) => println!("\nRETURNED ok"),
        Err(e) => println!("\nREFUSED {e}"),
    }
}

/// What `run` returned, or `None` when the host booted. The runners are turned off, so none can register.
fn boot(program: &str, variable: Option<&str>) -> Option<String> {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "require_script_tier_2181::host_child", "--nocapture", "--test-threads=1"])
        .env("TIER_CHILD", program)
        .env("RESTACT_BIND", "127.0.0.1:0")
        .env("RESTACT_JS_RUNNER_WASM", "off")
        .env("RESTACT_PY_RUNNER_WASM", "/nonexistent/py_runner.wasm")
        .env_remove("RESTACT_REQUIRE_SCRIPT_TIERS")
        .env_remove("RESTACT_DATABASE_URL")
        .env_remove("RESTACT_DATA_DIR")
        .env_remove("RESTACT_ISOLATION")
        .env_remove("RESTACT_SEED_DIRS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(v) = variable {
        cmd.env("RESTACT_REQUIRE_SCRIPT_TIERS", v);
    }
    let warm = shared_compile_cache::first_compile_lock(&cmd, &shared_compile_cache::env_runners(&cmd));
    let mut child = cmd.spawn_owned().expect("spawn child host");
    let (out, mut out_reader) = drained::spawn_reader(child.stdout.take().unwrap());
    let (err, mut err_reader) = drained::spawn_reader(child.stderr.take().unwrap());
    let text = |l: &drained::Log| String::from_utf8_lossy(&l.lock().unwrap()).into_owned();
    let deadline = Instant::now() + Duration::from_secs(90);
    let booted = loop {
        if child.try_wait().expect("wait for the child").is_some() {
            break false;
        }
        if text(&out).contains("REST:ACT host on http://") {
            warm.warmed(&text(&out));
            break true;
        }
        assert!(Instant::now() < deadline, "neither booted nor refused; stderr:\n{}", text(&err));
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = child.kill();
    let _ = child.wait();
    drained::finish(&mut out_reader, &out, "stdout");
    drained::finish(&mut err_reader, &err, "stderr");
    if booted {
        return None;
    }
    let (o, e) = (text(&out), text(&err));
    let line =
        o.lines().find_map(|l| l.strip_prefix("REFUSED ")).unwrap_or_else(|| panic!("stdout:\n{o}\nstderr:\n{e}"));
    assert!(e.contains(&format!("fatal: {line}")), "the refusal is logged too; stderr:\n{e}");
    Some(line.to_string())
}

const OFF: &str = "requires js, but RESTACT_JS_RUNNER_WASM=off turns that tier off; refusing to start";

fn the_program_alone_can_require_a_tier() {
    assert_eq!(boot("js", None).as_deref(), Some(format!("this program {OFF}").as_str()));
    let line = boot("python", None).expect("the boot is refused");
    assert!(
        line.starts_with(
            "this program requires python, but the Python runner did not register: cannot read /nonexistent/"
        ),
        "{line}"
    );
}

fn the_variable_adds_to_what_the_program_requires() {
    // Each side's tier is checked when the other side names a different one or nothing.
    assert_eq!(boot("js", Some("")).as_deref(), Some(format!("this program {OFF}").as_str()));
    assert_eq!(boot("", Some("js")).as_deref(), Some(format!("RESTACT_REQUIRE_SCRIPT_TIERS {OFF}").as_str()));
    assert_eq!(boot("js", Some("js")).as_deref(), Some(format!("RESTACT_REQUIRE_SCRIPT_TIERS {OFF}").as_str()));
    assert_eq!(boot("python", Some("js")).as_deref(), Some(format!("RESTACT_REQUIRE_SCRIPT_TIERS {OFF}").as_str()));
    assert_eq!(boot("js", Some("python")).as_deref(), Some(format!("this program {OFF}").as_str()));
}

fn a_program_that_requires_nothing_boots() {
    assert_eq!(boot("", None), None);
}

#[test]
fn require_script_tier_2181_batch_01() {
    batch!(
        the_program_alone_can_require_a_tier,
        the_variable_adds_to_what_the_program_requires,
        a_program_that_requires_nothing_boots,
    );
}
