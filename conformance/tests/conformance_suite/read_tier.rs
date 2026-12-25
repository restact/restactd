//! The upload refusal a read-tier server owes a component, which only a scripted server can show: it offers the
//! reads of the `object` interface without its writes.

use crate::stub::{self, dummy_fixture, run_conformance, serve, Reply, Req};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const ID: &str = "OBJ/READ-TIER-WRITE-REFUSED";
const Q_REFUSE: &str = "MUST refuse at upload, with `403` (`disallowed-import`), a component that imports a function";
const Q_NAMES: &str = "naming each such function the component imports";

/// What the server answers to the component upload.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Upload {
    NamesBoth,
    NamesOnlySetAt,
    NamesOnlySet,
    OtherCode,
    BadRequest,
    Accepted,
}

#[derive(Clone, Copy)]
struct Setup {
    upload: Upload,
    javascript: bool,
    wasm: bool,
    identity: bool,
    fixture: bool,
}

const FULL: Setup = Setup { upload: Upload::NamesBoth, javascript: true, wasm: true, identity: true, fixture: true };

fn refusal(status: u16, code: &str, detail: &str) -> Reply {
    Reply {
        content_type: "application/problem+json",
        ..Reply::json(status, json!({"title": "refused", "status": status, "restact_code": code, "detail": detail}))
    }
}

fn component_answer(upload: Upload) -> Reply {
    let lead = "the server offers only the read tier of rest-act:plugin/object; the component also imports";
    let both = format!("{lead} 'set', 'set-at'");
    match upload {
        Upload::NamesBoth => refusal(403, "disallowed-import", &both),
        Upload::NamesOnlySetAt => refusal(403, "disallowed-import", &format!("{lead} 'set-at'")),
        Upload::NamesOnlySet => refusal(403, "disallowed-import", &format!("{lead} 'set'")),
        Upload::OtherCode => refusal(403, "forbidden", &both),
        Upload::BadRequest => refusal(400, "invalid-input", &both),
        Upload::Accepted => Reply::json(201, json!({})),
    }
}

struct Ran {
    report: stub::Report,
    /// The bodies of the component uploads.
    components: Vec<Vec<u8>>,
    scripts: usize,
    fixture: Vec<u8>,
}

fn run(setup: Setup) -> Ran {
    let components: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let scripts: Arc<Mutex<usize>> = Arc::default();
    let (seen, deployed) = (components.clone(), scripts.clone());
    let mut features = vec!["object-data-read", "code-management"];
    if setup.identity {
        features.push("caller-identity");
    }
    let mut languages = Vec::new();
    if setup.wasm {
        languages.push("application/wasm");
    }
    if setup.javascript {
        languages.push("text/javascript");
    }
    let doc: Value = json!({
        "service": {"version": "0.1", "consistency": "conditional", "defaultCapabilities": {},
            "features": features, "acceptedSourceLanguages": languages},
        "verbs": []
    });
    let srv = serve(move |req: &Req| {
        let path = stub::percent_decode(req.path());
        match (req.method.as_str(), path.as_str()) {
            (_, "/.well-known/restact") => Reply::json(200, doc.clone()),
            ("POST", "/act/modules") if req.header("content-type") == Some("application/wasm") => {
                seen.lock().unwrap().push(req.body.clone());
                component_answer(setup.upload)
            }
            ("POST", "/act/modules") => {
                *deployed.lock().unwrap() += 1;
                Reply::json(201, json!({}))
            }
            ("POST", p) if p.ends_with(":go") => refusal(403, "forbidden", "writes are not offered"),
            ("POST", p) if p.ends_with(":probe") => {
                Reply { content_type: "text/plain", body: "caught:forbidden".into(), ..Reply::empty(200) }
            }
            ("PUT", _) => Reply::empty(201),
            ("GET", p) if p.starts_with("/act/") => Reply::json(200, json!({"k": "seed"})),
            _ => refusal(404, "not-found", "no such resource"),
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let probe = dummy_fixture(dir.path(), "obj_probe_wscope_sdk.wasm");
    let fixture = std::fs::read(&probe).unwrap();
    // An explicit path wins over a fixture installed beside the runner, so a missing file means none.
    let given = if setup.fixture { probe } else { dir.path().join("absent.wasm").to_string_lossy().into_owned() };
    let report = run_conformance(
        &srv.base,
        &[
            ("RESTACT_FIX_OBJPROBE", given.as_str()),
            ("RESTACT_CONFORMANCE_NO_SETUP", "1"),
            ("RESTACT_CONFORMANCE_ONLY", ID),
        ],
    );
    let components = components.lock().unwrap().clone();
    let scripts = *scripts.lock().unwrap();
    Ran { report, components, scripts, fixture }
}

#[track_caller]
fn assert_uploaded(ran: &Ran) {
    assert_eq!(
        ran.components,
        std::slice::from_ref(&ran.fixture),
        "the probe component was not uploaded: {}",
        ran.report.dump()
    );
}

#[track_caller]
fn assert_passes(setup: Setup) -> Ran {
    let ran = run(setup);
    assert_eq!(ran.report.tag(ID), "PASS", "{}", ran.report.dump());
    ran
}

/// The component leg fails for `upload`, with and without a script tier, quoting `sentence`.
#[track_caller]
fn assert_caught(upload: Upload, sentence: &str) {
    for javascript in [true, false] {
        let ran = run(Setup { upload, javascript, ..FULL });
        let rep = &ran.report;
        assert_eq!(rep.tag(ID), "FAIL", "{upload:?}, javascript {javascript}: {}", rep.dump());
        assert!(rep.detail(ID).contains(sentence), "{upload:?}: the note must quote '{sentence}': {}", rep.dump());
        assert_uploaded(&ran);
    }
}

#[test]
fn a_refusal_naming_both_functions_passes() {
    let ran = assert_passes(FULL);
    assert_uploaded(&ran);
    assert!(ran.scripts > 0, "the script legs did not run: {}", ran.report.dump());
}

#[test]
fn the_component_leg_runs_without_a_javascript_tier() {
    let ran = assert_passes(Setup { javascript: false, ..FULL });
    assert_uploaded(&ran);
    assert_eq!(ran.scripts, 0, "no script can be deployed here: {}", ran.report.dump());
}

#[test]
fn an_accepted_component_fails() {
    assert_caught(Upload::Accepted, Q_REFUSE);
}

#[test]
fn a_refusal_with_another_code_fails() {
    assert_caught(Upload::OtherCode, Q_REFUSE);
}

#[test]
fn a_400_refusal_fails() {
    assert_caught(Upload::BadRequest, Q_REFUSE);
}

#[test]
fn a_refusal_naming_only_set_at_fails() {
    assert_caught(Upload::NamesOnlySetAt, Q_NAMES);
}

#[test]
fn a_refusal_naming_only_set_fails() {
    assert_caught(Upload::NamesOnlySet, Q_NAMES);
}

#[test]
fn without_caller_identity_the_note_says_why_no_component_was_sent() {
    let ran = assert_passes(Setup { identity: false, ..FULL });
    assert!(ran.components.is_empty(), "uploaded without caller-identity: {}", ran.report.dump());
    assert!(ran.report.detail(ID).contains("caller-identity"), "{}", ran.report.dump());
}

#[test]
fn a_server_that_lists_no_wasm_upload_is_not_sent_one() {
    let ran = assert_passes(Setup { wasm: false, ..FULL });
    assert!(ran.components.is_empty(), "uploaded to a server without the language: {}", ran.report.dump());
    assert!(ran.report.detail(ID).contains("application/wasm"), "{}", ran.report.dump());
}

#[test]
fn without_the_fixture_the_note_names_it() {
    let ran = assert_passes(Setup { fixture: false, ..FULL });
    assert!(ran.components.is_empty(), "uploaded with no fixture: {}", ran.report.dump());
    assert!(ran.report.detail(ID).contains("RESTACT_FIX_OBJPROBE"), "{}", ran.report.dump());
}

#[test]
fn with_neither_leg_the_check_is_skipped() {
    let ran = run(Setup { javascript: false, identity: false, ..FULL });
    assert_eq!(ran.report.tag(ID), "SKIP", "{}", ran.report.dump());
    assert!(ran.components.is_empty(), "{}", ran.report.dump());
}
