//! A running verb's own `get` reads the store again after each declaration change, and after three changes in a row
//! it is refused `unavailable`: a native verb is told so, as for a store fault, and a script's call ends with it.

use std::time::Duration;

use axum::http::StatusCode;

use crate::tests::grants_tests::backends;
use crate::tests::plain_read_rules_places_tests::under;
use crate::tests::plain_read_rules_tests::{reads, Got, OWNER, PUBLIC};
use crate::tests::plain_read_rules_turns_tests::CAROL;
use crate::tests::running_read_rules_case_tests::{declare, route, At};
use crate::tests::running_read_rules_tests::{principal, Cfg, Fx, MEMBER, NONE, VALUE};
use crate::wasm_exec::{InvokeError, VerbKind};

struct Own {
    name: &'static str,
    /// The read list when the call starts.
    read: &'static [&'static str],
    /// The change after the frame loaded its copy, so the `get` reads the store.
    before: &'static [&'static str],
    /// The changes after each of those reads.
    during: &'static [&'static [&'static str]],
    want: Got,
}

const OWNS: [Own; 4] = [
    Own { name: "two changes ending open", read: OWNER, before: CAROL, during: &[OWNER, PUBLIC], want: Got::Value },
    Own {
        name: "two changes ending closed",
        read: PUBLIC,
        before: CAROL,
        during: &[PUBLIC, OWNER],
        want: Got::Nothing,
    },
    Own {
        name: "three changes ending open",
        read: OWNER,
        before: CAROL,
        during: &[OWNER, CAROL, PUBLIC],
        want: Got::Unavailable,
    },
    Own {
        name: "three changes ending closed",
        read: PUBLIC,
        before: OWNER,
        during: &[PUBLIC, CAROL, OWNER],
        want: Got::Unavailable,
    },
];

/// Bob's call of `verb` on the object, parked at its gate read for the first change and then held after each read
/// of the object. Returns what it answered, the holds reached and the reads of the object after the gate.
async fn call(fx: &Fx, verb: &str, input: String, keep: &str, case: &Own) -> (Got, usize, usize) {
    let o = fx.o();
    let park = fx.fault.park_next_get_attrs(&fx.gate());
    let exec = fx.exec.clone();
    let route = format!("{o}:{verb}");
    let thread =
        std::thread::spawn(move || exec.invoke(&route, Some(VerbKind::Action), &principal("bob"), input.into_bytes()));
    assert!(park.wait_reached(Duration::from_secs(60)), "the hold on the gate did not fire");
    declare(fx, keep, "instance", false, case.before, OWNER);
    let before = reads(fx, &o);
    let (out, made) = under(
        |hook| fx.fault.after_next_get_attrs(&o, hook),
        || {
            park.release();
            thread
        },
        case.during,
        |list| declare(fx, keep, "instance", false, list, OWNER),
    );
    let got = match out {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            if text.contains(VALUE) {
                Got::Value
            } else if text.contains("ERR:unavailable") {
                Got::Unavailable
            } else if text.contains(NONE) {
                Got::Nothing
            } else {
                Got::Other
            }
        }
        Err(InvokeError::Busy { retry_after_secs: 1, .. }) => Got::Unavailable,
        Err(_) => Got::Other,
    };
    (got, made, reads(fx, &o) - before)
}

fn judge(wrong: &mut Vec<String>, backend: &str, case: &Own, (out, made, read): (Got, usize, usize)) {
    // Three reads in every case: two changes and the read that stands, or three that each met one.
    if out != case.want || made != case.during.len() || read != 3 {
        wrong.push(format!(
            "[{backend}] {}: {out:?} after {made} holds and {read} reads, want {:?}",
            case.name, case.want
        ));
    }
}

#[tokio::test]
async fn a_native_verbs_own_get_is_refused_after_three_changes_in_a_row() {
    let mut wrong = Vec::new();
    for b in backends() {
        for case in &OWNS {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let keep = fx.seeded(case.read).await;
            let input = format!("{}\nget {MEMBER}", fx.hold());
            let seen = call(&fx, "run", input, &keep, case).await;
            judge(&mut wrong, b.name, case, seen);
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_script_verbs_own_get_is_refused_after_three_changes_in_a_row() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    let mut wrong = Vec::new();
    for b in backends() {
        for case in &OWNS {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
            let keep = route(&fx, At::Pattern);
            assert!(fx.seeded(case.read).await == keep, "setup: the declaring route");
            let gate = fx.gate();
            let source = format!(
                r#"function invoke(i){{ obj.getAt("{gate}","x"); try {{ var v=obj.get("{MEMBER}");
                    return (v===null||v===undefined)?"{NONE}":String(v); }} catch (e) {{ return "caught"; }} }}"#
            );
            let query = format!(
                "modules?verb={}/{{id}}:peek&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
                fx.root
            );
            let (status, body) = fx.send("POST", &query, "text/javascript", &source).await;
            assert_eq!(status, StatusCode::CREATED, "[{}] deploy the script verb: {body}", b.name);
            let seen = call(&fx, "peek", String::new(), &keep, case).await;
            judge(&mut wrong, b.name, case, seen);
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
