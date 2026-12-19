//! Which probe each write-scope cell deploys. RESTACT_FIX_OBJPROBE is the base-object probe every cell but one sends;
//! the publish cell needs the event world and reads RESTACT_FIX_OBJPROBE_EVENT, so a server without `event` still
//! takes the other cells' upload (it would refuse an upload importing `event` or `get-bytes`).

use crate::stub::{self, report_from, serve, Reply, Req};
use serde_json::json;
use std::sync::{Arc, Mutex};

const BASE: &[u8] = b"\0asm-WSCOPE-BASE-PROBE";
const EVENT: &[u8] = b"\0asm-WSCOPE-EVENT-PROBE";
const EVENT_VAR: &str = "RESTACT_FIX_OBJPROBE_EVENT";

type Deploys = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A host that advertises write scope and events, accepts every module deploy and records (verb, body); the cells fail
/// after their deploy, which is all these tests read.
fn host() -> (stub::Stub, Deploys) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let doc = json!({
        "service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
                    "features": ["invocation-write-scope", "event-subscriptions"]},
        "verbs": []
    });
    let srv = serve(move |req: &Req| match (req.method.as_str(), req.path()) {
        (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
        ("POST", "/act/modules") => {
            seen.lock().unwrap().push((req.query("verb").unwrap_or_default(), req.body.clone()));
            Reply::json(201, json!({}))
        }
        _ => Reply::json(404, json!({"title": "not found"})),
    });
    (srv, log)
}

/// Runs a copy of the runner at `<root>/bin`, so fixtures installed under `<root>/share` are found, with the three
/// probe variables cleared and then set from `env`.
fn run(base: &str, root: &std::path::Path, env: &[(&str, &std::path::Path)]) -> stub::Report {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("restact-conformance");
    std::fs::copy(env!("CARGO_BIN_EXE_restact-conformance"), &exe).unwrap();
    let mut cmd = std::process::Command::new(&exe);
    for k in [
        "RESTACT_FIX_OBJPROBE",
        EVENT_VAR,
        "RESTACT_FIX_BYTES",
        "RESTACT_FIX_DEMO",
        "RESTACT_FIX_WC",
        "RESTACT_FIX_NET",
        "RESTACT_FIX_COUNTER",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("RESTACT_BASE_URL", base)
        .env("RESTACT_CONFORMANCE_NO_SETUP", "1")
        .env("RESTACT_TOKEN_ALICE", "a")
        .env("RESTACT_TOKEN_BOB", "b");
    cmd.current_dir(root);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut out = cmd.output();
    // A parallel test's fork can briefly hold the just-copied file open for writing (ETXTBSY): retry.
    for _ in 0..50 {
        if !matches!(&out, Err(e) if e.raw_os_error() == Some(26)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
        out = cmd.output();
    }
    report_from(out.unwrap())
}

fn installed(root: &std::path::Path, files: &[(&str, &[u8])]) {
    let d = root.join("share/restact-conformance/fixtures");
    std::fs::create_dir_all(&d).unwrap();
    for (n, b) in files {
        std::fs::write(d.join(n), b).unwrap();
    }
}

fn verbs_with(log: &Mutex<Vec<(String, Vec<u8>)>>, body: &[u8]) -> Vec<String> {
    let mut v: Vec<String> = log.lock().unwrap().iter().filter(|(_, b)| b == body).map(|(n, _)| n.clone()).collect();
    v.sort();
    v.dedup();
    v
}

fn assert_deployed_something(log: &Mutex<Vec<(String, Vec<u8>)>>, rep: &stub::Report) {
    assert!(
        log.lock().unwrap().iter().any(|(n, _)| n == "wsrow:act" || n == "wspub:act"),
        "the intercept did not fire: no write-scope cell deployed a probe\n{}",
        rep.dump()
    );
}

#[test]
fn wscope_probe_fixture_resolution_env_override_and_event_skip() {
    // Installed fixtures: base probe for normal cells, event probe only for publish.
    {
        let root = tempfile::tempdir().unwrap();
        installed(
            root.path(),
            &[("obj_probe_wscope_sdk.wasm", BASE), ("obj_probe_sdk.wasm", EVENT), ("bytes_sdk.wasm", b"\0asm-bytes")],
        );
        let (srv, log) = host();
        let rep = run(&srv.base, root.path(), &[]);
        assert_deployed_something(&log, &rep);
        assert_eq!(
            verbs_with(&log, EVENT),
            ["wspub:act"],
            "only the publish cell may deploy the event probe\n{}",
            rep.dump()
        );
        let base = verbs_with(&log, BASE);
        assert!(
            base.contains(&"wsrow:act".to_string()),
            "the rows cell must deploy the base probe: {base:?}\n{}",
            rep.dump()
        );
        assert!(!base.contains(&"wspub:act".to_string()), "the publish cell deployed the base probe: {base:?}");
    }

    // Env variables name the probes and event variable serves only publish.
    {
        let root = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let (base_p, event_p) = (files.path().join("base.wasm"), files.path().join("event.wasm"));
        std::fs::write(&base_p, BASE).unwrap();
        std::fs::write(&event_p, EVENT).unwrap();
        let (srv, log) = host();
        let rep = run(&srv.base, root.path(), &[("RESTACT_FIX_OBJPROBE", &base_p), (EVENT_VAR, &event_p)]);
        assert_deployed_something(&log, &rep);
        assert_eq!(verbs_with(&log, EVENT), ["wspub:act"], "{}", rep.dump());
        assert!(verbs_with(&log, BASE).contains(&"wsrow:act".to_string()), "{}", rep.dump());
        assert!(!verbs_with(&log, BASE).contains(&"wspub:act".to_string()), "the publish cell deployed the base probe");
    }

    // Without the event probe, only OPT/WSCOPE-PUBLISH skips and names the variable.
    {
        let root = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        let base_p = files.path().join("base.wasm");
        std::fs::write(&base_p, BASE).unwrap();
        let (srv, log) = host();
        let rep = run(&srv.base, root.path(), &[("RESTACT_FIX_OBJPROBE", &base_p)]);
        assert_deployed_something(&log, &rep);
        assert_eq!(rep.tag("OPT/WSCOPE-PUBLISH"), "SKIP", "{}", rep.dump());
        assert!(
            rep.detail("OPT/WSCOPE-PUBLISH").contains(EVENT_VAR),
            "the skip must name {EVENT_VAR}: {}",
            rep.detail("OPT/WSCOPE-PUBLISH")
        );
        assert!(
            !log.lock().unwrap().iter().any(|(n, _)| n == "wspub:act"),
            "the publish cell deployed without its probe"
        );
        for (id, (tag, detail)) in &rep.verdicts {
            if id.starts_with("OPT/WSCOPE-") && id != "OPT/WSCOPE-PUBLISH" {
                assert!(!(tag == "SKIP" && detail.contains(EVENT_VAR)), "{id} reads {EVENT_VAR}: {detail}");
            }
        }
    }
}
