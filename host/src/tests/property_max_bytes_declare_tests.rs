//! Declaring `maxBytes`: the values it takes, the stored record, where it shows and what a refusal says.

use super::*;

// ---- declaring ----------------------------------------------------------------------------------------

#[tokio::test]
async fn the_member_takes_an_integer_from_one_to_the_object_cap() {
    let fx = fixture(backends().remove(0).store, false).await;
    let route = keep(&fx);
    for good in ["1", "200.0", "1048576"] {
        let max: Value = serde_json::from_str(good).expect("number");
        declare(&fx, json!([with(decl(None), "maxBytes", max)])).await;
    }
    let uri = format!("/act/{route}/props");
    let read = || req(&fx, "alice", "GET", &uri, JSON, "");
    let before = read().await.text;
    let mut wrong = Vec::new();
    for bad in ["0", "-1", "1.5", "\"200\"", "null", "1048577", "true", "[1]"] {
        let max: Value = serde_json::from_str(bad).expect("json");
        let r = props(&fx, &route, json!([with(decl(None), "maxBytes", max)])).await;
        if r.status != StatusCode::BAD_REQUEST || r.code() != "invalid-input" || read().await.text != before {
            wrong.push(format!("{bad}: {}", r.brief()));
        }
    }
    for (what, default) in [("a string", json!("abcde")), ("a list", json!(["a"]))] {
        let r = props(&fx, &route, json!([with(decl(Some(4)), "default", default)])).await;
        if r.status != StatusCode::BAD_REQUEST || r.code() != "invalid-input" || read().await.text != before {
            wrong.push(format!("default over the limit, {what}: {}", r.brief()));
        }
    }
    clean(wrong);
    declare(&fx, json!([with(decl(Some(4)), "default", json!("abcd"))])).await;
}

const PLAIN: &str = r#"{"name":"closed","scope":"instance","acl":{"read":["public"],"write":["public"]}}"#;

/// The stored form of a declaration without the member, as written today.
fn plain_record(fx: &Fx, route: &str) -> String {
    let record = fx.st.store.deployment(route).expect("read").expect("record");
    serde_json::to_string(&record.data_properties[0]).expect("record")
}

#[tokio::test]
async fn control_a_declaration_without_a_limit_is_stored_as_before() {
    let fx = fixture(backends().remove(0).store, false).await;
    declare(&fx, json!([serde_json::from_str::<Value>(PLAIN).expect("json")])).await;
    let stored = plain_record(&fx, &keep(&fx));
    assert!(!stored.contains("maxBytes"), "{stored}");
    let loaded: PropertyDefRecord = serde_json::from_str(&stored).expect("an old record loads");
    assert_eq!(serde_json::to_string(&loaded).expect("record"), stored);
}

#[tokio::test]
async fn only_a_declaration_with_a_limit_carries_the_member() {
    let fx = fixture(backends().remove(0).store, false).await;
    let route = keep(&fx);
    declare(&fx, json!([decl(None)])).await;
    let plain = plain_record(&fx, &route);
    declare(&fx, json!([decl(Some(7))])).await;
    let limited: Value = serde_json::from_str(&plain_record(&fx, &route)).expect("json");
    assert_eq!(limited["maxBytes"], 7, "the record keeps the limit");
    declare(&fx, json!([decl(None)])).await;
    assert_eq!(plain_record(&fx, &route), plain, "without it the record is as before");
}

/// Every declaration of MEMBER anywhere in `v`.
fn declarations<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(m) => {
            if m.get("name").and_then(Value::as_str) == Some(MEMBER) {
                out.push(v);
            }
            m.values().for_each(|v| declarations(v, out));
        }
        Value::Array(a) => a.iter().for_each(|v| declarations(v, out)),
        _ => {}
    }
}

#[tokio::test]
async fn the_limit_shows_where_the_declaration_does() {
    let fx = fixture(backends().remove(0).store, false).await;
    let route = keep(&fx);
    declare(&fx, json!([decl(Some(4321))])).await;
    crate::discovery::refresh_advertised_features(&fx.st);
    let surfaces = [
        "/.well-known/restact".to_string(),
        "/openapi.json".to_string(),
        format!("/act/{route}/props"),
        format!("/act/{route}/meta"),
    ];
    let mut wrong = Vec::new();
    for uri in &surfaces {
        let r = req(&fx, "alice", "GET", uri, JSON, "").await;
        let mut found = Vec::new();
        declarations(&r.json, &mut found);
        if found.is_empty() || !found.iter().all(|d| d["maxBytes"] == 4321) {
            wrong.push(format!("{uri}: {} {found:?}", r.status));
        }
    }
    let policy = json!({ "read": ["owner"], "execute": ["owner"] });
    let r = put(&fx, "alice", &format!("{route}/policy"), policy).await;
    assert!(r.status.is_success(), "setup policy: {}", r.text);
    for uri in &surfaces {
        let r = req(&fx, "bob", "GET", uri, JSON, "").await;
        // Whole words only: a generated name can hold the digits.
        if r.text.split(|c: char| !c.is_alphanumeric() && c != '_').any(|word| word == "4321") {
            wrong.push(format!("{uri}: shown to a caller who may not see the verb"));
        }
    }
    clean(wrong);
}

#[tokio::test]
async fn the_feature_token_is_advertised_and_in_the_schema() {
    let fx = fixture(backends().remove(0).store, false).await;
    declare(&fx, json!([decl(Some(4))])).await;
    crate::discovery::refresh_advertised_features(&fx.st);
    let r = req(&fx, "alice", "GET", "/.well-known/restact", JSON, "").await;
    let features = r.json["service"]["features"].as_array().expect("features").clone();
    assert!(features.contains(&json!("property-max-bytes")), "advertised");
    let schema: Value =
        serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema");
    let defs = &schema["$defs"];
    assert!(defs["featureToken"].to_string().contains("\"property-max-bytes\""), "the token is in the schema");
    assert_eq!(defs["dataProperty"]["properties"]["maxBytes"]["type"], "integer", "the member is in the schema");
    assert_eq!(defs["dataProperty"]["properties"]["maxBytes"]["minimum"], 1);
}

#[tokio::test]
async fn the_refusal_names_the_property_and_the_limit_only() {
    for b in backends() {
        let fx = fixture(b.store.clone(), false).await;
        declare(&fx, json!([decl(Some(17))])).await;
        let value = "z".repeat(4243);
        let o = fx.o();
        let mut texts = vec![
            patch(&fx, "bob", &o, json!({ MEMBER: value })).await.text,
            put(&fx, "bob", &o, json!({ MEMBER: value })).await.text,
        ];
        texts.push(set_at_if(&fx, "bob", &o, json!(value), None).await.1);
        for text in texts {
            // The instance and path members of a problem body name the request's own target.
            let detail = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["detail"].as_str().map(String::from))
                .unwrap_or(text);
            let n = b.name;
            assert!(detail.contains(MEMBER) && detail.contains("17"), "[{n}] property and limit: {detail}");
            for told in ["4243", "zzzz", "keep", "alice", "{id}", fx.root.as_str()] {
                assert!(!detail.contains(told), "[{n}] the text tells {told}: {detail}");
            }
        }
    }
}
