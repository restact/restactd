//! A property-ordered walk whose page the scan cap ends on a long sort key. It goes on after that row. When the row
//! changed or left between the two pages, no other row is skipped; rows sharing its first 1,024 bytes may come again.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::json;

use super::*;
use crate::page_token::TokenPlane;
use crate::store::{Attrs, Store};
use crate::tests::grants_tests::{backends, uniq};

fn bob() -> Principal {
    Principal { subject: Some("bob".into()), ..Default::default() }
}

fn row(k: &str) -> Attrs {
    let mut a = Attrs::new();
    // Anyone reads an `anonymous` record that has no `$policy`.
    a.insert("$owner".into(), json!("anonymous"));
    a.insert("k".into(), json!(k));
    a
}

/// Six rows whose keys share more than 1,024 bytes, one before them and one after, in `k` order.
fn seed(store: &Arc<dyn Store>, root: &str) -> Vec<String> {
    let shared = "m".repeat(1500);
    let mut keys = vec!["a".to_string()];
    keys.extend((0..6).map(|i| format!("{shared}{i}")));
    keys.push("z".to_string());
    keys.iter()
        .enumerate()
        .map(|(i, k)| {
            let path = format!("{root}/r{i}");
            store.put_attrs(&path, &row(k)).expect("seed");
            path
        })
        .collect()
}

fn page(exec: &WasmtimeExecutor, root: &str, descending: bool, token: Option<&str>) -> (Vec<String>, Option<String>) {
    let (rows, next) = exec
        .ctx
        .query_objects_until(
            TokenPlane::Query,
            &format!("{root}/"),
            Some("k"),
            descending,
            None,
            50,
            token,
            &bob(),
            3,
            20_000,
            None,
        )
        .expect("page");
    (rows.into_iter().map(|o| o.path).collect(), next)
}

/// What happens to the row the first page stopped at, before the second is asked for.
#[derive(Clone, Copy, Debug)]
enum Then {
    Stays,
    Leaves,
    Moves,
}

#[test]
fn a_walk_capped_on_a_long_key_skips_no_row() {
    for b in backends() {
        for descending in [false, true] {
            for then in [Then::Stays, Then::Leaves, Then::Moves] {
                let root: String = uniq("lk").chars().filter(char::is_ascii_alphanumeric).collect();
                let root = root.to_lowercase();
                let paths = seed(&b.store, &root);
                let exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
                let at = format!("{} desc={descending} {then:?}", b.name);
                let (first, mut token) = page(&exec, &root, descending, None);
                assert!(token.is_some(), "{at}: the cap ended the page");
                let last = first.last().expect("rows").clone();
                match then {
                    Then::Stays => {}
                    Then::Leaves => b.store.delete_attrs(&last).expect("delete"),
                    // Past the end it is walking to, so it is met once more there.
                    Then::Moves => {
                        let k = if descending { "0" } else { "zz" };
                        b.store.put_attrs(&last, &row(k)).expect("move");
                    }
                }
                let mut seen = first;
                for _ in 0..50 {
                    let Some(t) = token else { break };
                    let (rows, next) = page(&exec, &root, descending, Some(&t));
                    seen.extend(rows);
                    token = next;
                }
                assert!(token.is_none(), "{at}: the walk did not end");
                let unique: HashSet<&String> = seen.iter().collect();
                assert_eq!(unique.len(), paths.len(), "{at}: a row was skipped: {seen:?}");
                if matches!(then, Then::Stays) {
                    assert_eq!(seen.len(), paths.len(), "{at}: a row repeated: {seen:?}");
                    let mut want = paths.clone();
                    if descending {
                        want.reverse();
                    }
                    assert_eq!(seen, want, "{at}: order");
                }
                for outside in [&paths[0], &paths[7]] {
                    if *outside != last {
                        let times = seen.iter().filter(|p| *p == outside).count();
                        assert_eq!(times, 1, "{at}: {outside} does not share the long prefix: {seen:?}");
                    }
                }
            }
        }
    }
}
