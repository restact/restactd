//! A row of a listing or a query batch is answered by the declaration in force, like a single read (ADR-0080).
//!
//! Every held case stops the reader right after it loaded the batch, and the row that changes is its second.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{json, Value};

use crate::tests::grants_tests::backends;
use crate::tests::plain_read_rules_tests::{got, reads, stop, Got, OWNER, PUBLIC};
use crate::tests::running_read_rules_case_tests::{declare, route, At, OTHER};
use crate::tests::running_read_rules_tests::{open_rules, principal, Cfg, Fx, MEMBER, VALUE};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Plane {
    /// `GET /act`: path order, returning the member.
    Listing,
    /// A verb's query of whole rows.
    Query,
    /// A verb's query of selected members.
    Selected,
}

pub(super) const PLANES: [Plane; 3] = [Plane::Listing, Plane::Query, Plane::Selected];

/// One row of a page: its last segment, what it gave for the member, and whether it is ordered by the value.
#[derive(Debug, PartialEq)]
pub(super) struct Row {
    pub(super) name: String,
    pub(super) got: Got,
}

#[derive(Debug, PartialEq)]
pub(super) struct Page {
    pub(super) rows: Vec<Row>,
    /// A listing's rows shown as a path alone.
    bare: Vec<String>,
    /// Rows whose sort value is the fixture's value.
    ordered_on_value: Vec<String>,
    pub(super) next: Option<String>,
    pub(super) refused: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Ask<'a> {
    pub(super) filter: Option<&'a str>,
    pub(super) order: bool,
    pub(super) token: Option<&'a str>,
}

pub(super) fn page_reader(fx: &Fx, plane: Plane, ask: Ask<'_>) -> Box<dyn FnOnce() -> Page + Send> {
    let (exec, prefix) = (fx.exec.clone(), format!("{}/", fx.root));
    let (filter, order, token) = (ask.filter.map(str::to_string), ask.order, ask.token.map(str::to_string));
    Box::new(move || {
        let ctx = exec.ctx();
        let bob = principal("bob");
        let mask: BTreeSet<String> = [MEMBER.to_string(), "x".to_string()].into();
        let filter = filter.as_deref().map(|v| (MEMBER, v));
        let name = |path: &str| path.rsplit('/').next().unwrap_or_default().to_string();
        let mut page = Page { rows: vec![], bare: vec![], ordered_on_value: vec![], next: None, refused: false };
        let limit = if order { 3 } else { 2 };
        match plane {
            Plane::Listing => match ctx.list_page(&prefix, filter, &mask, limit, token.as_deref(), &bob, None) {
                Ok((rows, next)) => {
                    for r in rows {
                        if r.members.is_none() {
                            page.bare.push(name(&r.path));
                        }
                        page.rows.push(Row { name: name(&r.path), got: got(r.values.get(MEMBER)) });
                    }
                    page.next = next;
                }
                Err(_) => page.refused = true,
            },
            Plane::Query | Plane::Selected => {
                let select = (plane == Plane::Selected).then_some(&mask);
                let order = order.then_some(MEMBER);
                match ctx.query_selected(&prefix, order, false, filter, limit, token.as_deref(), &bob, select) {
                    Ok((rows, next)) => {
                        for r in rows {
                            if r.order_value == VALUE {
                                page.ordered_on_value.push(name(&r.path));
                            }
                            page.rows.push(Row { name: name(&r.path), got: got(r.readable.get(MEMBER)) });
                        }
                        page.next = next;
                    }
                    Err(_) => page.refused = true,
                }
            }
        }
        page
    })
}

#[derive(Clone, Copy, Debug)]
enum Change {
    ErasedThenOpened,
    ErasedThenRemoved,
    Opened,
    Narrowed,
    OtherTree,
    /// The row is deleted, then the rule opens.
    GoneThenOpened,
    /// The row takes another value, then another reader is named beside everybody.
    Moved,
}

pub(super) fn row(fx: &Fx, name: &str) -> String {
    format!("{}/{name}", fx.root)
}

/// Rows `a`, `b` and `c`; only `b` holds the fixture's value.
pub(super) async fn set_up(fx: &Fx, read: &[&str]) -> String {
    let keep = route(fx, At::Pattern);
    declare(fx, &keep, "instance", false, read, OWNER);
    for (name, value) in [("a", OTHER), ("b", VALUE), ("c", OTHER)] {
        fx.put(&row(fx, name), json!({ "x": "1", MEMBER: value })).await;
    }
    keep
}

async fn apply(fx: &Fx, keep: &str, change: Change) {
    let erase = json!({ "x": "1", MEMBER: Value::Null });
    match change {
        Change::ErasedThenOpened => {
            fx.put(&row(fx, "b"), erase).await;
            declare(fx, keep, "instance", false, PUBLIC, OWNER);
        }
        Change::ErasedThenRemoved => {
            fx.put(&row(fx, "b"), erase).await;
            open_rules(&fx.exec, keep);
            let (status, _) = fx.send("DELETE", &format!("{keep}/code"), "application/json", "").await;
            assert_eq!(status.as_u16(), 204, "setup: remove the declaring verb");
        }
        Change::Opened => declare(fx, keep, "instance", false, PUBLIC, OWNER),
        Change::Narrowed => declare(fx, keep, "instance", false, OWNER, OWNER),
        Change::GoneThenOpened => {
            let (status, _) = fx.send("DELETE", &row(fx, "b"), "application/json", "").await;
            assert_eq!(status.as_u16(), 204, "setup: delete the row");
            declare(fx, keep, "instance", false, PUBLIC, OWNER);
        }
        Change::Moved => {
            fx.put(&row(fx, "b"), json!({ "x": "1", MEMBER: OTHER })).await;
            declare(fx, keep, "instance", false, &["public", "sub:carol"], OWNER);
        }
        Change::OtherTree => {
            declare(fx, &format!("{}x/{{id}}:keep", fx.root), "instance", false, OWNER, OWNER);
        }
    }
}

/// The page read while the batch is held across `change`, and whether any row was read again.
async fn held_page(fx: &Fx, keep: &str, plane: Plane, ask: Ask<'_>, change: Change) -> (Page, bool) {
    let (reached, go, hook) = stop();
    fx.fault.after_next_load(hook);
    let thread = std::thread::spawn(page_reader(fx, plane, ask));
    assert!(reached.recv_timeout(Duration::from_secs(60)).is_ok(), "{plane:?}: the hold did not fire");
    apply(fx, keep, change).await;
    let all = || ["a", "b", "c"].iter().map(|n| reads(fx, &row(fx, n))).sum::<usize>();
    let held = all();
    let _ = go.send(());
    let page = thread.join().expect("reader thread");
    (page, all() != held)
}

pub(super) fn rows(of: &[(&str, Got)]) -> Vec<Row> {
    of.iter().map(|(n, g)| Row { name: n.to_string(), got: *g }).collect()
}

struct Case {
    change: Change,
    read: &'static [&'static str],
    /// The first page's rows; `c` follows on the next page.
    first: [Got; 2],
    last: Got,
}

#[tokio::test]
async fn a_held_batch_row_is_answered_by_the_rule_in_force() {
    use Got::{Kept, Nothing, Value as Given};
    let cases = [
        Case { change: Change::ErasedThenOpened, read: OWNER, first: [Kept, Nothing], last: Kept },
        Case { change: Change::ErasedThenRemoved, read: OWNER, first: [Kept, Nothing], last: Kept },
        Case { change: Change::Opened, read: OWNER, first: [Kept, Given], last: Kept },
        Case { change: Change::Narrowed, read: PUBLIC, first: [Nothing, Nothing], last: Nothing },
        Case { change: Change::OtherTree, read: PUBLIC, first: [Kept, Given], last: Kept },
    ];
    let mut wrong = Vec::new();
    for b in backends() {
        for plane in PLANES {
            for c in &cases {
                let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                let keep = set_up(&fx, c.read).await;
                let (page, again) = held_page(&fx, &keep, plane, Ask::default(), c.change).await;
                let at = format!("[{}] {plane:?} {:?}", b.name, c.change);
                if page.refused || page.rows != rows(&[("a", c.first[0]), ("b", c.first[1])]) {
                    wrong.push(format!("{at}: the first page {:?}", page.rows));
                }
                if matches!(c.change, Change::OtherTree) && again {
                    wrong.push(format!("{at}: a row was read again"));
                }
                let Some(token) = page.next else {
                    wrong.push(format!("{at}: no next page"));
                    continue;
                };
                let ask = Ask { token: Some(&token), ..Ask::default() };
                let rest = std::thread::spawn(page_reader(&fx, plane, ask)).join().expect("reader thread");
                if rest.refused || rest.rows != rows(&[("c", c.last)]) || rest.next.is_some() {
                    wrong.push(format!("{at}: the next page {:?}", rest.rows));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_held_batch_filter_does_not_match_an_erased_value() {
    let cases = [
        (Change::ErasedThenOpened, OWNER, vec![]),
        (Change::ErasedThenRemoved, OWNER, vec![]),
        (Change::Opened, OWNER, rows(&[("b", Got::Value)])),
        (Change::Narrowed, PUBLIC, vec![]),
    ];
    let mut wrong = Vec::new();
    for b in backends() {
        for plane in PLANES {
            for (change, read, want) in &cases {
                let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                let keep = set_up(&fx, read).await;
                let ask = Ask { filter: Some(VALUE), ..Ask::default() };
                let (page, _) = held_page(&fx, &keep, plane, ask, *change).await;
                if page.refused || page.rows != *want || page.next.is_some() {
                    wrong.push(format!("[{}] {plane:?} {change:?}: {:?}", b.name, page.rows));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_held_batch_is_not_ordered_on_an_erased_value() {
    let mut wrong = Vec::new();
    for b in backends() {
        for plane in [Plane::Query, Plane::Selected] {
            for (change, read, want) in [
                (Change::ErasedThenOpened, OWNER, false),
                (Change::ErasedThenRemoved, OWNER, false),
                (Change::Opened, OWNER, true),
                (Change::Narrowed, PUBLIC, false),
            ] {
                let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                let keep = set_up(&fx, read).await;
                // Every row fits one page, so the order of the values does not decide which rows are on it.
                let ask = Ask { order: true, ..Ask::default() };
                let (first, _) = held_page(&fx, &keep, plane, ask, change).await;
                let mut ordered = first.ordered_on_value;
                if let Some(token) = &first.next {
                    let ask = Ask { order: true, token: Some(token), ..Ask::default() };
                    let rest = std::thread::spawn(page_reader(&fx, plane, ask)).join().expect("reader thread");
                    ordered.extend(rest.ordered_on_value);
                }
                // A narrowed rule under a column order may refuse the page.
                let refused = first.refused && !matches!(change, Change::Narrowed);
                if refused || ordered.iter().any(|n| n == "b") != want {
                    wrong.push(format!("[{}] {plane:?} {change:?}", b.name));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A row whose `list` names the caller and whose `read` does not stays a path alone.
#[tokio::test]
async fn a_row_shown_as_a_path_alone_stays_one() {
    let mut wrong = Vec::new();
    for b in backends() {
        for change in [Change::ErasedThenOpened, Change::Opened, Change::Narrowed] {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let keep = set_up(&fx, OWNER).await;
            let only_listed = json!({ "x": "1", MEMBER: VALUE, "$policy": {
                "read": ["owner"], "list": ["sub:bob"], "write": ["owner"], "delete": ["owner"] } });
            let (status, _) = fx.send("PUT", &row(&fx, "b"), "application/json", &only_listed.to_string()).await;
            assert!(status.is_success(), "setup: list the row only");
            let (reached, go, hook) = stop();
            fx.fault.after_next_load(hook);
            let thread = std::thread::spawn(page_reader(&fx, Plane::Listing, Ask::default()));
            assert!(reached.recv_timeout(Duration::from_secs(60)).is_ok(), "the hold did not fire");
            match change {
                Change::Narrowed => declare(&fx, &keep, "instance", false, &["owner", "sub:carol"], OWNER),
                _ => declare(&fx, &keep, "instance", false, PUBLIC, OWNER),
            }
            let _ = go.send(());
            let page = thread.join().expect("reader thread");
            let b_row = page.rows.iter().find(|r| r.name == "b");
            if page.bare != ["b"] || b_row.map(|r| r.got) != Some(Got::Nothing) {
                wrong.push(format!("[{}] {change:?}", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// With no declaration change each row of a page is read as often as before: once, in one load.
#[tokio::test]
async fn a_page_with_no_declaration_change_reads_each_row_once() {
    let mut wrong = Vec::new();
    for b in backends() {
        for plane in PLANES {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            set_up(&fx, PUBLIC).await;
            let all = || ["a", "b", "c"].map(|n| reads(&fx, &row(&fx, n)));
            let (before, loads) = (all(), fx.fault.load_log().len());
            let page = std::thread::spawn(page_reader(&fx, plane, Ask::default())).join().expect("reader thread");
            assert!(!page.refused && page.rows.len() == 2, "[{}] {plane:?}: control", b.name);
            let made = std::array::from_fn::<usize, 3, _>(|i| all()[i] - before[i]);
            let made_loads = fx.fault.load_log().len() - loads;
            if made != [1, 1, 1] || made_loads != 1 {
                wrong.push(format!("[{}] {plane:?}: reads {made:?} in {made_loads} loads", b.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A row that is gone when it is read again leaves the page, and so does one no longer at the place its value had.
#[tokio::test]
async fn a_held_batch_passes_over_a_row_that_went_or_moved() {
    let kept = || rows(&[("a", Got::Kept), ("c", Got::Kept)]);
    let mut wrong = Vec::new();
    for b in backends() {
        for (plane, order, change) in [
            (Plane::Listing, false, Change::GoneThenOpened),
            (Plane::Query, false, Change::GoneThenOpened),
            (Plane::Selected, false, Change::GoneThenOpened),
            (Plane::Query, true, Change::GoneThenOpened),
            (Plane::Query, true, Change::Moved),
            (Plane::Selected, true, Change::Moved),
        ] {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let read = if matches!(change, Change::Moved) { PUBLIC } else { OWNER };
            let keep = set_up(&fx, read).await;
            let (page, _) = held_page(&fx, &keep, plane, Ask { order, ..Ask::default() }, change).await;
            if page.refused || page.rows != kept() || !page.ordered_on_value.is_empty() {
                wrong.push(format!("[{}] {plane:?} {order} {change:?}: {:?}", b.name, page.rows));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
