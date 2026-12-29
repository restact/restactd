//! A row read again is not a further row against a query's scan bound (ADR-0080).

use std::cell::Cell;
use std::sync::Arc;

use serde_json::json;

use crate::store::MemStore;
use crate::tests::plain_read_rules_places_tests::under;
use crate::tests::plain_read_rules_tests::{OWNER, PUBLIC};
use crate::tests::plain_read_rules_turns_tests::CAROL;
use crate::tests::running_read_rules_case_tests::{declare, route, At, OTHER};
use crate::tests::running_read_rules_tests::{principal, Cfg, Fx, MEMBER};
use crate::PageTokenError;

/// The most rows one query examines.
const BOUND: usize = 10_000;

/// `count` rows, under a rule that places them one by one when ordered on the member.
async fn set_up(fx: &Fx, count: usize) -> (String, Vec<String>) {
    let keep = route(fx, At::Pattern);
    declare(fx, &keep, "instance", false, OWNER, OWNER);
    let paths: Vec<String> = (0..count).map(|i| format!("{}/r{i:05}", fx.root)).collect();
    fx.put(&paths[0], json!({ "x": "1", MEMBER: OTHER })).await;
    let stored = fx.st.store.get_attrs(&paths[0]).expect("read");
    for path in &paths[1..] {
        fx.st.store.put_attrs(path, &stored).expect("setup row");
    }
    (keep, paths)
}

/// How the ordered query ended, held after the batch load and then after each read of the rows in `then`.
async fn ask(count: usize, then: &[usize], changes: &[&[&str]]) -> (Result<usize, String>, usize) {
    let fx = Fx::new(Arc::new(MemStore::new()), Cfg::default()).await;
    let (keep, paths) = set_up(&fx, count).await;
    let (exec, prefix) = (fx.exec.clone(), format!("{}/", fx.root));
    let read = move || {
        let bob = principal("bob");
        match exec.ctx().query_selected(&prefix, Some(MEMBER), false, None, 2, None, &bob, None) {
            Ok((rows, _)) => Ok(rows.len()),
            Err(PageTokenError::ScanBound) => Err("scan bound".to_string()),
            Err(PageTokenError::Unready(_)) => Err("unready".to_string()),
            Err(_) => Err("other".to_string()),
        }
    };
    if changes.is_empty() {
        return (std::thread::spawn(read).join().expect("reader thread"), 0);
    }
    let hold = Cell::new(0);
    under(
        |hook| match hold.replace(hold.get() + 1) {
            0 => fx.fault.after_next_load(hook),
            n => fx.fault.after_next_get_attrs(&paths[then[n - 1]], hook),
        },
        || std::thread::spawn(read),
        changes,
        |list| declare(&fx, &keep, "instance", false, list, OWNER),
    )
}

/// A name, the rows whose loads are held, the read lists set there, and the rows of the page or its refusal.
type Case<'a> = (&'a str, &'a [usize], &'a [&'a [&'a str]], Result<usize, String>);

#[tokio::test]
async fn a_query_at_the_scan_bound_answers_across_declaration_changes() {
    let cases: [Case; 4] = [
        ("control", &[], &[], Ok(2)),
        ("one change", &[], &[PUBLIC], Ok(2)),
        ("three changes, three rows", &[1, 2], &[CAROL, OWNER, PUBLIC], Ok(2)),
        ("three changes, one row", &[0, 0], &[CAROL, OWNER, PUBLIC], Err("unready".to_string())),
    ];
    // Control: the bound is the host's.
    assert_eq!(ask(BOUND + 1, &[], &[]).await.0, Err("scan bound".to_string()), "one row more than the bound");
    let mut wrong = Vec::new();
    for (name, then, changes, want) in cases {
        let (out, made) = ask(BOUND, then, changes).await;
        if out != want || made != changes.len() {
            wrong.push(format!("{name}: {out:?} after {made} holds"));
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
