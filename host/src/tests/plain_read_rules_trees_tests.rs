//! A page over two object trees: a declaration change in one reads that tree's rows again, and no other, and counts
//! against each row on its own.

use std::collections::BTreeSet;

use serde_json::json;

use crate::tests::grants_tests::backends_own_db;
use crate::tests::plain_read_rules_batch_tests::{rows, Plane, Row};
use crate::tests::plain_read_rules_places_tests::under;
use crate::tests::plain_read_rules_tests::{got, reads, Got, OWNER, PUBLIC};
use crate::tests::plain_read_rules_turns_tests::CAROL;
use crate::tests::running_read_rules_case_tests::{declare, OTHER};
use crate::tests::running_read_rules_tests::{principal, Cfg, Fx, MEMBER, VALUE};
use std::cell::Cell;

/// The listing, the two query forms, and the query ordered on the member, which not everybody may read.
const ASKS: [(Plane, bool); 4] =
    [(Plane::Listing, false), (Plane::Query, false), (Plane::Selected, false), (Plane::Query, true)];

const NAMES: [&str; 5] = ["a1", "a2", "b1", "b2", "b3"];

fn path(fx: &Fx, name: &str) -> String {
    format!("{}{}/{name}", fx.root, &name[..1])
}

/// Rows of both trees, each tree with its own declaration closed to the caller. Returns the second tree's.
async fn set_up(fx: &Fx) -> String {
    let [first, second] = ["a", "b"].map(|tree| format!("{}{tree}/{{id}}:keep", fx.root));
    declare(fx, &first, "instance", false, OWNER, OWNER);
    declare(fx, &second, "instance", false, OWNER, OWNER);
    for name in NAMES {
        let value = if name == "b3" { VALUE } else { OTHER };
        fx.put(&path(fx, name), json!({ "x": "1", MEMBER: value })).await;
    }
    second
}

/// The whole store's page by row name, or nothing when it was refused.
fn page(fx: &Fx, (plane, ordered): (Plane, bool)) -> impl FnOnce() -> Option<Vec<Row>> + use<> {
    let exec = fx.exec.clone();
    move || {
        let ctx = exec.ctx();
        let bob = principal("bob");
        let mask: BTreeSet<String> = [MEMBER.to_string(), "x".to_string()].into();
        let name = |path: &str| path.rsplit('/').next().unwrap_or_default().to_string();
        let found: Option<Vec<Row>> = match plane {
            Plane::Listing => ctx
                .list_page("", None, &mask, 10, None, &bob, None)
                .ok()
                .map(|(r, _)| r.iter().map(|r| Row { name: name(&r.path), got: got(r.values.get(MEMBER)) }).collect()),
            Plane::Query | Plane::Selected => {
                let select = (plane == Plane::Selected).then_some(&mask);
                let order = ordered.then_some(MEMBER);
                ctx.query_selected("", order, false, None, 10, None, &bob, select).ok().map(|(r, _)| {
                    r.iter().map(|r| Row { name: name(&r.path), got: got(r.readable.get(MEMBER)) }).collect()
                })
            }
        };
        found.map(|mut rows| {
            // The store holds the fixture's root as well.
            rows.retain(|r| NAMES.contains(&r.name.as_str()));
            rows.sort_by(|a, b| a.name.cmp(&b.name));
            rows
        })
    }
}

fn row_reads(fx: &Fx) -> [usize; 5] {
    NAMES.map(|name| reads(fx, &path(fx, name)))
}

#[tokio::test]
async fn a_change_in_one_tree_reads_only_that_trees_rows_again() {
    use Got::{Kept, Nothing, Value};
    let mut wrong = Vec::new();
    for ask in ASKS {
        for b in backends_own_db().await {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let second = set_up(&fx).await;
            let before = row_reads(&fx);
            let read = page(&fx, ask);
            let (found, made) = under(
                |hook| fx.fault.after_next_load(hook),
                || std::thread::spawn(read),
                &[PUBLIC],
                |list| declare(&fx, &second, "instance", false, list, OWNER),
            );
            let at = format!("[{}] {ask:?}", b.name);
            assert!(made == 1, "{at}: the hold did not fire");
            let want = rows(&[("a1", Nothing), ("a2", Nothing), ("b1", Kept), ("b2", Kept), ("b3", Value)]);
            if found.as_ref() != Some(&want) {
                wrong.push(format!("{at}: {found:?}"));
            }
            let again: Vec<usize> = row_reads(&fx).iter().zip(before).map(|(now, was)| now - was).collect();
            if again != [1, 1, 2, 2, 2] {
                wrong.push(format!("{at}: reads {again:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The changes come after the batch load, after the second row of the tree is read again, and after its third.
#[tokio::test]
async fn three_changes_met_by_different_rows_do_not_refuse_the_page() {
    use Got::{Nothing, Value};
    let mut wrong = Vec::new();
    for ask in ASKS {
        for b in backends_own_db().await {
            let fx = Fx::new(b.store.clone(), Cfg::default()).await;
            let second = set_up(&fx).await;
            let before = row_reads(&fx);
            let (b2, b3) = (path(&fx, "b2"), path(&fx, "b3"));
            let hold = Cell::new(0);
            let read = page(&fx, ask);
            let (found, made) = under(
                |hook| match hold.replace(hold.get() + 1) {
                    0 => fx.fault.after_next_load(hook),
                    1 => fx.fault.after_next_get_attrs(&b2, hook),
                    _ => fx.fault.after_next_get_attrs(&b3, hook),
                },
                || std::thread::spawn(read),
                &[CAROL, OWNER, PUBLIC],
                |list| declare(&fx, &second, "instance", false, list, OWNER),
            );
            let at = format!("[{}] {ask:?}", b.name);
            let want = rows(&[("a1", Nothing), ("a2", Nothing), ("b1", Nothing), ("b2", Nothing), ("b3", Value)]);
            if made != 3 || found.as_ref() != Some(&want) {
                wrong.push(format!("{at}: {found:?} after {made} holds"));
            }
            let again: Vec<usize> = row_reads(&fx).iter().zip(before).map(|(now, was)| now - was).collect();
            if again != [1, 1, 2, 3, 3] {
                wrong.push(format!("{at}: reads {again:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}
