//! `maxBytes` in the overlap check of two owners' declarations (ADR-0238 D6, ADR-0220).

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::{name, worlds, HI, LO};
use crate::policy::ObjectBinding;

fn with(n: &str, member: &str, v: &Value) -> Value {
    let mut d = json!({ "name": n });
    d[member] = v.clone();
    d
}

async fn a_lower_owners_entry_with(member: &str, theirs: Value, others: [Value; 2]) {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let n = name("r");
        w.saved(HI, &hi, vec![with(&n, member, &theirs)]).await;
        for v in &others {
            w.refused(&w.props(LO, &lo, vec![with(&n, member, v)]).await, "another value");
        }
        assert!(w.stored(&lo).is_empty(), "[{}] a refused save stores nothing", w.ctx);
    }
}

#[tokio::test]
async fn a_lower_owners_limit_over_a_higher_owners_name_is_409() {
    a_lower_owners_entry_with("maxBytes", json!(10), [json!(4), json!(100)]).await;
}

#[tokio::test]
async fn control_a_lower_owners_default_over_a_higher_owners_name_is_409() {
    a_lower_owners_entry_with("default", json!("ten"), [json!("four"), json!("hundred")]).await;
}

/// A later save of the lower owner's entry passes only while it is unchanged.
async fn a_change_of_only(member: &str, kept: Value, other: Value) {
    for w in worlds(ObjectBinding::Strict) {
        let (hi, lo) = w.tree().await;
        let n = name("r");
        w.saved(LO, &lo, vec![with(&n, member, &kept)]).await;
        w.saved(HI, &hi, vec![with(&n, member, &kept)]).await;
        let r = w.props(LO, &lo, vec![with(&n, member, &kept)]).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] unchanged: {}", w.ctx, r.text);
        w.refused(&w.props(LO, &lo, vec![with(&n, member, &other)]).await, "only the member changes");
        w.refused(&w.props(LO, &lo, vec![json!({"name": n})]).await, "only the member goes");
        let r = w.get(LO, &format!("/act/{lo}/props")).await;
        let entries = r.json["dataProperties"].as_array().expect("dataProperties");
        assert_eq!(entries.len(), 1, "[{}] one entry: {}", w.ctx, r.text);
        assert_eq!(entries[0][member], kept, "[{}] unchanged: {}", w.ctx, r.text);
    }
}

#[tokio::test]
async fn a_change_of_only_the_limit_is_a_changed_entry() {
    a_change_of_only("maxBytes", json!(10), json!(4)).await;
}

#[tokio::test]
async fn control_a_change_of_only_the_default_is_a_changed_entry() {
    a_change_of_only("default", json!("ten"), json!("four")).await;
}
