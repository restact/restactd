//! The exact edge of the parsed-size cap (restactd#2360), measured with the host's own estimate.

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::strict_json::{parsed_size, MAX_OBJECT_PARSED_BYTES};
use crate::tests::grants_tests::{backends, state_on, token, uniq};
use crate::tests::object_parsed_cap_tests::{records, rq, tag};

/// Room for what the host adds to the written members, such as `$owner`.
const SLACK: usize = 4096;

/// The most records whose estimate stays at or below `limit`.
fn most_records_within(limit: usize) -> usize {
    let (mut lo, mut hi) = (0usize, 1usize << 17);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if parsed_size(&records(mid)) <= limit {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

#[test]
fn object_parsed_cap_limit_is_the_stated_one() {
    assert_eq!(MAX_OBJECT_PARSED_BYTES, 24 << 20);
}

#[tokio::test(flavor = "multi_thread")]
async fn object_parsed_cap_admits_at_the_limit_and_refuses_just_over() {
    let st = state_on(backends().remove(0).store);
    let alice = token(&uniq("alice"));
    let t = tag();
    let fits = most_records_within(MAX_OBJECT_PARSED_BYTES - SLACK);
    let over = most_records_within(MAX_OBJECT_PARSED_BYTES + SLACK) + 1;
    for (name, count, want) in [("fits", fits, StatusCode::CREATED), ("over", over, StatusCode::PAYLOAD_TOO_LARGE)] {
        let body: Value = json!({ "k": records(count) });
        let body = serde_json::to_vec(&body).expect("body");
        let r = rq(&st, "PUT", &format!("/act/{t}/{name}"), &alice, body).await;
        assert_eq!(r.status, want, "{name}: {count} records: {}", r.text);
    }
}
