//! A row of a listing or a query is read again after a declaration change that its judging met, and after three
//! changes in a row met by one row the page is refused (`503`, `Retry-After: 1` over HTTP). The other rows of the
//! batch are loaded once.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::grants_tests::{backends, token};
use crate::tests::plain_read_rules_batch_tests::{page_reader, row, rows, set_up, Ask, Page, Plane, Row, PLANES};
use crate::tests::plain_read_rules_places_tests::under;
use crate::tests::plain_read_rules_tests::{got, reads, Got, OWNER, PUBLIC};
use crate::tests::plain_read_rules_turns_tests::TURNS;
use crate::tests::running_read_rules_case_tests::{declare, deploy_declarer, set_props, OTHER};
use crate::tests::running_read_rules_change_tests::prop;
use crate::tests::running_read_rules_tests::{principal, Cfg, Fx, MEMBER, VALUE};

/// Holds the reader after its batch load, then after each further read of `row`.
fn batch_then_row<'a>(fx: &'a Fx, row: &'a str) -> impl Fn(Box<dyn FnOnce() + Send>) + 'a {
    let batch = Cell::new(true);
    move |hook| {
        if batch.replace(false) {
            fx.fault.after_next_load(hook);
        } else {
            fx.fault.after_next_get_attrs(row, hook);
        }
    }
}

/// The first page's rows and the last row, for a caller the rule in force admits or not.
fn pages(open: bool) -> (Vec<Row>, Vec<Row>) {
    let (kept, given) = if open { (Got::Kept, Got::Value) } else { (Got::Nothing, Got::Nothing) };
    (rows(&[("a", kept), ("b", given)]), rows(&[("c", kept)]))
}

#[tokio::test]
async fn a_page_is_refused_after_three_changes_during_one_row() {
    let mut wrong = Vec::new();
    for b in backends() {
        for plane in PLANES {
            for t in &TURNS {
                let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                let keep = set_up(&fx, t.read).await;
                let (first_row, second_row) = (row(&fx, "a"), row(&fx, "b"));
                let before = (reads(&fx, &first_row), reads(&fx, &second_row));
                let read = page_reader(&fx, plane, Ask::default());
                let (page, made) = under(
                    batch_then_row(&fx, &first_row),
                    || std::thread::spawn(read),
                    t.changes,
                    |list| declare(&fx, &keep, "instance", false, list, OWNER),
                );
                let at = format!("[{}] {plane:?} {}", b.name, t.name);
                // The first row meets every change. The second is read again only where the page goes on.
                let second = if t.want == Got::Unavailable { 1 } else { 2 };
                let made_reads = (reads(&fx, &first_row) - before.0, reads(&fx, &second_row) - before.1);
                if made != t.changes.len() || made_reads != (3, second) {
                    wrong.push(format!("{at}: {made} holds, reads {made_reads:?}"));
                }
                if t.want == Got::Unavailable {
                    if !page.refused {
                        wrong.push(format!("{at}: not refused {:?}", page.rows));
                    }
                    continue;
                }
                let (first, last) = pages(t.want == Got::Value);
                if page.refused || page.rows != first {
                    wrong.push(format!("{at}: the first page {:?}", page.rows));
                }
                let Some(token) = page.next else {
                    wrong.push(format!("{at}: no next page"));
                    continue;
                };
                let ask = Ask { token: Some(&token), ..Ask::default() };
                let rest = std::thread::spawn(page_reader(&fx, plane, ask)).join().expect("reader thread");
                if rest.refused || rest.rows != last || rest.next.is_some() {
                    wrong.push(format!("{at}: the next page {:?}", rest.rows));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

type Listed = (StatusCode, Option<String>, Vec<(String, Got)>, bool);

/// `GET /act` of the fixture's rows as bob: status, `Retry-After`, each row and whether a next page is offered.
fn list(st: Arc<AppState>, root: String) -> impl FnOnce() -> Listed {
    move || {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async move {
            let req = Request::builder()
                .method("GET")
                .uri(format!("/act?prefix={root}/&pageSize=2&readMask={MEMBER}"))
                .header(header::AUTHORIZATION, format!("Bearer {}", token("bob")))
                .body(Body::empty())
                .expect("request");
            let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
            let status = resp.status();
            let after = resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(String::from);
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            let body: Value = serde_json::from_slice(&body).unwrap_or_default();
            let rows = body["objects"]
                .as_array()
                .map(|all| {
                    all.iter()
                        .map(|o| {
                            let name = o["path"].as_str().and_then(|p| p.rsplit('/').next()).unwrap_or_default();
                            (name.to_string(), got(o["values"].get(MEMBER)))
                        })
                        .collect()
                })
                .unwrap_or_default();
            (status, after, rows, body.get("nextPageToken").is_some())
        })
    }
}

#[tokio::test]
async fn an_http_listing_is_refused_503_after_three_changes_during_one_row() {
    let mut wrong = Vec::new();
    for b in backends() {
        for t in &TURNS {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let keep = set_up(&fx, t.read).await;
            let read = list(fx.st.clone(), fx.root.clone());
            let first_row = row(&fx, "a");
            let ((status, after, listed, more), made) = under(
                batch_then_row(&fx, &first_row),
                || std::thread::spawn(read),
                t.changes,
                |list| declare(&fx, &keep, "instance", false, list, OWNER),
            );
            let right = match t.want {
                Got::Unavailable => status == StatusCode::SERVICE_UNAVAILABLE && after.as_deref() == Some("1"),
                want => {
                    let (first, _) = pages(want == Got::Value);
                    let first: Vec<_> = first.into_iter().map(|r| (r.name, r.got)).collect();
                    status == StatusCode::OK && listed == first && more
                }
            };
            if !right || made != t.changes.len() {
                wrong.push(format!("[{}] {}: {status} {listed:?} after {made} holds", b.name, t.name));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Rows `r00` to `r65`, of which `r00` and `r64` match the filter, so a page of them takes two batches.
async fn two_batches(fx: &Fx, read: &[&str]) -> String {
    let keep = set_up(fx, read).await;
    for name in ["a", "b", "c"] {
        let (status, _) = fx.send("DELETE", &row(fx, name), "application/json", "").await;
        assert!(status.is_success(), "setup: remove a row");
    }
    for i in 0..66 {
        let pick = if i == 0 || i == 64 { "y" } else { "n" };
        let value = if i == 64 { VALUE } else { OTHER };
        fx.put(&row(fx, &format!("r{i:02}")), json!({ "pick": pick, MEMBER: value })).await;
    }
    keep
}

fn picked(fx: &Fx, plane: Plane) -> impl FnOnce() -> Page2 {
    let (exec, prefix) = (fx.exec.clone(), format!("{}/", fx.root));
    move || {
        let ctx = exec.ctx();
        let bob = principal("bob");
        let mask: BTreeSet<String> = [MEMBER.to_string(), "pick".to_string()].into();
        let filter = Some(("pick", "y"));
        let name = |path: &str| path.rsplit('/').next().unwrap_or_default().to_string();
        let found = match plane {
            Plane::Listing => ctx
                .list_page(&prefix, filter, &mask, 2, None, &bob, None)
                .map(|(r, _)| r.iter().map(|r| Row { name: name(&r.path), got: got(r.values.get(MEMBER)) }).collect()),
            Plane::Query | Plane::Selected => {
                let select = (plane == Plane::Selected).then_some(&mask);
                ctx.query_selected(&prefix, None, false, filter, 2, None, &bob, select).map(|(r, _)| {
                    r.iter().map(|r| Row { name: name(&r.path), got: got(r.readable.get(MEMBER)) }).collect()
                })
            }
        };
        found.ok()
    }
}

/// The page's rows, or nothing when it was refused.
type Page2 = Option<Vec<Row>>;

#[tokio::test]
async fn a_change_during_the_second_batch_leaves_the_first_batch_as_read() {
    let mut wrong = Vec::new();
    for b in backends() {
        for plane in PLANES {
            for (read, then, first, second) in
                [(OWNER, PUBLIC, Got::Nothing, Got::Value), (PUBLIC, OWNER, Got::Kept, Got::Nothing)]
            {
                let fx = Fx::new(b.store.clone(), Cfg::default()).await;
                let keep = two_batches(&fx, read).await;
                let at = format!("[{}] {plane:?} {first:?}", b.name);

                let loads = fx.fault.load_log().len();
                let control = std::thread::spawn(picked(&fx, plane)).join().expect("reader thread");
                assert!(control.is_some_and(|r| r.len() == 2), "{at}: control");
                assert!(fx.fault.load_log().len() - loads == 2, "{at}: the page takes two batches");

                let (first_row, second_row) = (row(&fx, "r00"), row(&fx, "r64"));
                let before = (reads(&fx, &first_row), reads(&fx, &second_row));
                // The first hold passes with no change; the second is where the declaration changes.
                let read = picked(&fx, plane);
                let (page, made) = under(
                    |hook| fx.fault.after_next_load(hook),
                    || std::thread::spawn(read),
                    &[&[], then],
                    |list| {
                        if !list.is_empty() {
                            declare(&fx, &keep, "instance", false, list, OWNER);
                        }
                    },
                );
                let want = rows(&[("r00", first), ("r64", second)]);
                if made != 2 || page.as_ref() != Some(&want) {
                    wrong.push(format!("{at}: {page:?} after {made} holds"));
                }
                let again = (reads(&fx, &first_row) - before.0, reads(&fx, &second_row) - before.1);
                if again != (1, 2) {
                    wrong.push(format!("{at}: reads of a row of each batch {again:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_change_to_another_name_during_a_batch_costs_no_further_load() {
    let mut wrong = Vec::new();
    for b in backends() {
        for plane in PLANES {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            set_up(&fx, PUBLIC).await;
            let other = format!("{}/a:keep2", fx.root);
            let loads = fx.fault.load_log().len();
            let all = || ["a", "b", "c"].map(|n| reads(&fx, &row(&fx, n)));
            let before = all();
            let read = page_reader(&fx, plane, Ask::default());
            let (page, made): (Page, usize) = under(
                |hook| fx.fault.after_next_load(hook),
                || std::thread::spawn(read),
                &[OWNER],
                |list| {
                    deploy_declarer(&fx, &other);
                    set_props(&fx, &other, vec![prop("unrelated", "instance", list, list)]);
                },
            );
            let at = format!("[{}] {plane:?}", b.name);
            assert!(made == 1, "{at}: the hold did not fire");
            if page.refused || page.rows != pages(true).0 {
                wrong.push(format!("{at}: the page {:?}", page.rows));
            }
            let made_loads = fx.fault.load_log().len() - loads;
            let read_again = std::array::from_fn::<usize, 3, _>(|i| all()[i] - before[i]);
            if made_loads != 1 || read_again != [1, 1, 1] {
                wrong.push(format!("{at}: {made_loads} loads, reads {read_again:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
