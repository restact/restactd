//! A write that also changes `maxBytes` is not the opening write of ADR-0222 D6.

use serde_json::{json, Value};

use super::*;

/// The verb's closed entry holds `member`: only an opening write that keeps its value is admitted.
async fn opening_write_keeps(member: &str, stored: Value, changed: [Value; 2]) {
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Strict);
        let o = fx.obj("o");
        let with = |mut def: Value, v: &Value| {
            def[member] = v.clone();
            def
        };
        let route = stranded(&fx, &o, FORMS[0], with(closed(), &stored)).await;
        let body = Some(jsonb(json!({"read": ["public"]})));
        let gate = send(&fx.st, "PUT", &policy_uri(&route), Some(&fx.id.alice), body).await;
        assert_eq!(gate.json["restact_code"], json!("object-binding"), "[{n}] {}", gate.text);
        let before = fx.declared(&route);
        let tag = props_tag(&fx.st, &fx.id.alice, &route).await;
        let cases = [
            ("value changed", with(opened(), &changed[0])),
            ("value changed again", with(opened(), &changed[1])),
            ("value dropped", opened()),
        ];
        for (label, def) in cases {
            let r = declare_if(&fx.st, &fx.id.alice, &route, &tag, &[def]).await;
            assert_eq!(wire(&r, "", ""), wire(&gate, "", ""), "[{n} {label}]");
            assert_eq!(fx.declared(&route), before, "[{n} {label}] unchanged");
        }
        assert_no_content(n, &declare_if(&fx.st, &fx.id.alice, &route, &tag, &[with(opened(), &stored)]).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_changes_the_limit_is_not_an_opening_write() {
    opening_write_keeps("maxBytes", json!(10), [json!(20), json!(4)]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn control_a_write_that_changes_the_default_is_not_an_opening_write() {
    opening_write_keeps("default", json!("ten"), [json!("twenty"), json!("four")]).await;
}
