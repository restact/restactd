//! The number of values and of non-empty objects in one JSON document is bounded. A value is any scalar, array or
//! object (the root included); an empty object is a value but not a counted object.
//!
//! Names start `json_ceiling_`. The HTTP cells loop [backends] (Mem, Fs and, with the `postgres`
//! feature and `RESTACT_DATABASE_URL`, PostgreSQL).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::strict_json::{
    from_slice, from_slice_allow_nul, repeat_detail, repeat_refusal, typed_from_slice, MAX_JSON_OBJECTS,
    MAX_JSON_VALUES,
};
use crate::tests::grants_tests::{backends, state_on, token, uniq};
use crate::tests::object_parsed_cap_tests::{assert_cap_detail, HALF, OVER, UNDER};
use crate::wasm_exec::{InvokeError, MAX_OBJECT_BYTES};

// ---- fixtures ----------------------------------------------------------------------------------

/// `[0,0,...]` holding exactly `total` values (the array itself is one).
fn zeros(total: usize) -> Vec<u8> {
    let n = total - 1;
    let mut s = String::with_capacity(2 * n + 2);
    s.push('[');
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push('0');
    }
    s.push(']');
    s.into_bytes()
}

/// An array of `n` copies of `item`.
fn repeated(item: &str, n: usize) -> String {
    let mut s = String::with_capacity((item.len() + 1) * n + 2);
    s.push('[');
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push_str(item);
    }
    s.push(']');
    s
}

/// An array of `n` non-empty objects: `n` objects and `2n + 1` values.
fn objects(n: usize) -> Vec<u8> {
    repeated(r#"{"a":0}"#, n).into_bytes()
}

fn refusal_names(msg: &str, what: &str, limit: usize, noun: &str) {
    assert!(
        msg.contains("more than") && msg.contains(&limit.to_string()) && msg.contains(noun),
        "{what}: the refusal names the limit and what it counts, got {msg:?}"
    );
}

/// Every parser and the validator agree on a document: `ok` admits it everywhere, otherwise each refuses it with the named limit.
fn assert_verdict(doc: &[u8], what: &str, refused: Option<(usize, &str)>) {
    let results = [
        ("from_slice", from_slice(doc).map(|_| ())),
        ("from_slice_allow_nul", from_slice_allow_nul(doc).map(|_| ())),
        ("typed_from_slice", typed_from_slice::<Value>(doc).map(|_| ())),
    ];
    let detail = repeat_detail(doc);
    match refused {
        None => {
            for (name, r) in results {
                assert!(
                    r.is_ok(),
                    "{what}: {name} refused a document at or under the ceiling: {:?}",
                    r.err().map(|e| e.to_string())
                );
            }
            assert_eq!(detail, None, "{what}: the validator refused a document at or under the ceiling");
            assert!(repeat_refusal(doc, "x").is_none(), "{what}: repeat_refusal refused it");
        }
        Some((limit, noun)) => {
            for (name, r) in results {
                let e = r.err().unwrap_or_else(|| panic!("{what}: {name} admitted a document over the ceiling"));
                refusal_names(&e.to_string(), &format!("{what}: {name}"), limit, noun);
            }
            let d = detail.unwrap_or_else(|| panic!("{what}: the validator admitted a document over the ceiling"));
            refusal_names(&d, &format!("{what}: repeat_detail"), limit, noun);
            let resp = repeat_refusal(doc, "x").unwrap_or_else(|| panic!("{what}: repeat_refusal admitted it"));
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{what}");
        }
    }
}

// ---- unit: the value ceiling ---------------------------------------------------------------------

fn json_ceiling_values_at_the_ceiling_pass_and_one_over_is_refused() {
    assert_verdict(&zeros(MAX_JSON_VALUES), "values at the ceiling", None);
    assert_verdict(&zeros(MAX_JSON_VALUES + 1), "values one over", Some((MAX_JSON_VALUES, "values")));
}

fn json_ceiling_an_empty_object_counts_as_a_value_but_not_as_an_object() {
    // 70000 empty objects are more than the object ceiling and far under the value ceiling: they pass.
    assert_verdict(repeated("{}", 70_000).as_bytes(), "empty objects are not counted objects", None);
    // The array and every {} are values: MAX-1 of them is exactly the ceiling, MAX is one over.
    assert_verdict(repeated("{}", MAX_JSON_VALUES - 1).as_bytes(), "empty objects at the value ceiling", None);
    assert_verdict(
        repeated("{}", MAX_JSON_VALUES).as_bytes(),
        "empty objects one over the value ceiling",
        Some((MAX_JSON_VALUES, "values")),
    );
}

fn json_ceiling_scalars_arrays_and_nested_arrays_all_count() {
    // Strings and nested empty arrays count the same as numbers.
    let strings = repeated("\"s\"", MAX_JSON_VALUES);
    assert_verdict(strings.as_bytes(), "strings one over", Some((MAX_JSON_VALUES, "values")));
    let nested = repeated("[]", MAX_JSON_VALUES);
    assert_verdict(nested.as_bytes(), "empty arrays one over", Some((MAX_JSON_VALUES, "values")));
}

// ---- unit: the object ceiling ----------------------------------------------------------------------

fn json_ceiling_non_empty_objects_at_the_ceiling_pass_and_one_over_is_refused() {
    assert_verdict(&objects(MAX_JSON_OBJECTS), "objects at the ceiling", None);
    assert_verdict(&objects(MAX_JSON_OBJECTS + 1), "objects one over", Some((MAX_JSON_OBJECTS, "non-empty objects")));
}

fn json_ceiling_objects_are_counted_at_every_depth() {
    // Half at the top level of an array, half inside members of one wrapping object.
    let half = repeated(r#"{"a":0}"#, MAX_JSON_OBJECTS / 2 + 1);
    let doc = format!(r#"{{"x":{half},"y":{half}}}"#);
    assert_verdict(doc.as_bytes(), "objects spread across members", Some((MAX_JSON_OBJECTS, "non-empty objects")));
    // The same split exactly at the ceiling: the wrapping object is one of the counted objects.
    let under = repeated(r#"{"a":0}"#, MAX_JSON_OBJECTS / 2 - 1);
    let at = format!(r#"{{"x":{under},"y":{under},"z":{{"a":0}}}}"#);
    assert_verdict(at.as_bytes(), "wrapper plus members exactly at the ceiling", None);
    let over = format!(r#"{{"x":{under},"y":{under},"z":{{"a":0}},"w":{{"a":0}}}}"#);
    assert_verdict(over.as_bytes(), "wrapper plus members one over", Some((MAX_JSON_OBJECTS, "non-empty objects")));
}

// ---- unit: documents that are legitimate at the largest storable size -----------------------------------------------------------

fn json_ceiling_a_one_mib_flat_array_of_numbers_is_admitted() {
    let doc = zeros(MAX_OBJECT_BYTES / 2);
    assert!(doc.len() <= MAX_OBJECT_BYTES);
    assert_verdict(&doc, "1 MiB of zeros", None);
}

fn json_ceiling_a_one_mib_array_of_realistic_records_is_admitted() {
    let rec = r#"{"id":12345,"name":"abcdefgh","tags":["x","y"],"ok":true}"#;
    let n = MAX_OBJECT_BYTES / (rec.len() + 1);
    let doc = repeated(rec, n);
    assert!(doc.len() > MAX_OBJECT_BYTES - 2 * rec.len() && doc.len() <= MAX_OBJECT_BYTES);
    assert_verdict(doc.as_bytes(), "1 MiB of records", None);
}

fn json_ceiling_still_names_a_repeated_member_first_in_a_small_document() {
    let e = repeat_detail(br#"{"a":1,"a":2}"#).expect("repeat flagged");
    assert!(e.contains("duplicate"), "{e}");
    assert_eq!(repeat_detail(br#"{"a":{"b":[1,2,{"c":3}]}}"#), None);
}

// ---- unit: the value form (verb tier) ------------------------------------------------------------------

fn json_ceiling_value_in_refuses_a_json_value_over_the_ceiling() {
    use crate::wasm_exec::rest_act::plugin::object::PropertyValue::Json;
    use crate::wasm_exec::value_in;
    match value_in(Json(String::from_utf8(objects(MAX_JSON_OBJECTS + 1)).unwrap())) {
        Err(InvokeError::Refused { code, detail }) => {
            assert_eq!(code, "invalid-input");
            refusal_names(&detail, "value_in", MAX_JSON_OBJECTS, "non-empty objects");
        }
        other => panic!("expected invalid-input, got {other:?}"),
    }
    // Control: the ceiling itself is a value.
    let ok = value_in(Json(String::from_utf8(objects(MAX_JSON_OBJECTS)).unwrap())).expect("at the ceiling");
    assert_eq!(ok.as_array().map(Vec::len), Some(MAX_JSON_OBJECTS));
}

// ---- the write core: the merged object ---------------------------------------------------------------------------------

fn attrs_of(parts: &[(&str, usize)]) -> crate::store::Attrs {
    parts
        .iter()
        .map(|(k, n)| (k.to_string(), serde_json::from_slice::<Value>(&objects(*n)).expect("fixture")))
        .collect()
}

/// An embedder's `object_put` reaches no body parse, so the merged-object check is what bounds it. Past the
/// count ceiling it is still refused by name; under it, the parsed-size cap refuses first (restactd#2360).
async fn json_ceiling_the_write_core_counts_all_property_values_together() {
    use crate::tests::nul_refusal_tests::{principal, Fx};
    for b in backends() {
        let n = b.name;
        let f = Fx::new(b.store.clone(), false);
        let alice = principal("alice");
        let refusal = |r: Result<_, InvokeError>, what: &str| match r {
            Err(InvokeError::TooLarge(m)) | Err(InvokeError::Refused { detail: m, .. }) => m,
            other => panic!("[{n}] {what}: expected a ceiling refusal, got {other:?}"),
        };
        let count = |r: Result<_, InvokeError>, what: &str| {
            let m = refusal(r, what);
            assert!(
                m.contains("more than") && m.contains("non-empty objects"),
                "[{n}] {what}: the refusal names the limit: {m:?}"
            );
        };
        let size =
            |r: Result<_, InvokeError>, what: &str| assert_cap_detail(&refusal(r, what), &format!("[{n}] {what}"));

        // The property map is one of the counted objects, so the largest single value holds one fewer than the ceiling.
        let one = f.path("one");
        count(f.exec.object_put(&one, &alice, attrs_of(&[("a", MAX_JSON_OBJECTS + 1)]), None), "one property over");
        count(
            f.exec.object_put(&f.path("wrapper"), &alice, attrs_of(&[("a", MAX_JSON_OBJECTS)]), None),
            "one property at the ceiling, with the property map one over",
        );
        size(f.exec.object_put(&one, &alice, attrs_of(&[("a", OVER)]), None), "one property over the cap");
        assert!(f.store.get_attrs(&one).map(|m| m.is_empty()).unwrap_or(true), "[{n}] a refused put stored something");

        let two = f.path("two");
        size(f.exec.object_put(&two, &alice, attrs_of(&[("a", HALF), ("b", HALF)]), None), "two properties in one put");

        let merge = f.path("merge");
        f.exec.object_put(&merge, &alice, attrs_of(&[("a", HALF)]), None).expect("first half");
        size(f.exec.object_put(&merge, &alice, attrs_of(&[("b", HALF)]), None), "second half merged");
        let stored = f.attrs(&merge);
        assert!(stored.get("a").is_some() && stored.get("b").is_none(), "[{n}] the refused put changed the object");

        // Controls (the route is live): one property under the cap, and two that stay under it together.
        f.exec.object_put(&f.path("at"), &alice, attrs_of(&[("a", UNDER)]), None).expect("under the cap");
        let under = f.path("under");
        f.exec.object_put(&under, &alice, attrs_of(&[("a", UNDER / 2)]), None).expect("first");
        f.exec.object_put(&under, &alice, attrs_of(&[("b", UNDER / 2)]), None).expect("together under the cap");
    }
}

// ---- HTTP: the data plane ---------------------------------------------------------------------------------------------------

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

async fn rq(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, body: Vec<u8>) -> R {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("request");
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    R { status, text: String::from_utf8_lossy(&bytes).to_string(), json }
}

fn tag() -> String {
    uniq("j").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

fn member(name: &str, n: usize) -> Vec<u8> {
    let mut b = format!("{{\"{name}\":").into_bytes();
    b.extend(objects(n));
    b.push(b'}');
    b
}

async fn json_ceiling_data_plane_put_over_the_ceiling_is_400_and_stores_nothing() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let t = tag();
        // Control first (the route is live); a body at the count ceiling parses and meets the parsed-size cap.
        let at = format!("{t}/at");
        let r = rq(&st, "PUT", &format!("/act/{at}"), &alice, member("k", UNDER)).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] a body under the cap: {}", r.text);

        let capped = format!("{t}/capped");
        let r = rq(&st, "PUT", &format!("/act/{capped}"), &alice, member("k", MAX_JSON_OBJECTS - 1)).await;
        assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "[{n}] {}", r.text);
        assert_eq!(r.json["restact_code"], "object-too-large", "[{n}] {}", r.text);
        assert_cap_detail(r.json["detail"].as_str().unwrap_or(""), &format!("[{n}] PUT at the count ceiling"));
        let g = rq(&st, "GET", &format!("/act/{capped}"), &alice, vec![]).await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] a refused PUT stores nothing: {}", g.text);

        let over = format!("{t}/over");
        let r = rq(&st, "PUT", &format!("/act/{over}"), &alice, member("k", MAX_JSON_OBJECTS + 1)).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{n}] {}", r.text);
        assert_eq!(r.json["restact_code"], "invalid-input", "[{n}] {}", r.text);
        refusal_names(
            r.json["detail"].as_str().unwrap_or(""),
            &format!("[{n}] PUT"),
            MAX_JSON_OBJECTS,
            "non-empty objects",
        );
        let g = rq(&st, "GET", &format!("/act/{over}"), &alice, vec![]).await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] a refused PUT stores nothing: {}", g.text);
    }
}

/// A stored object's own body is a document the parsers admit: what the write core accepts reads back and writes back.
/// The parsed-size cap, not the count ceiling, sets the largest such object.
async fn json_ceiling_a_stored_object_at_the_ceiling_reads_back_and_writes_back() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let path = format!("{}/full", tag());
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, member("k", HALF)).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        let g = rq(&st, "GET", &format!("/act/{path}"), &alice, vec![]).await;
        assert_eq!(g.status, StatusCode::OK, "[{n}]");
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, g.text.clone().into_bytes()).await;
        assert!(r.status.is_success(), "[{n}] the stored body written back: {} {}", r.status, r.text);
    }
}

async fn json_ceiling_data_plane_writes_cannot_merge_past_the_ceiling() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        let path = format!("{}/merge", tag());
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, member("a", HALF)).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] first half: {}", r.text);
        let r = rq(&st, "PUT", &format!("/act/{path}"), &alice, member("b", HALF)).await;
        assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "[{n}] second half must be refused: {}", r.text);
        assert_eq!(r.json["restact_code"], "object-too-large", "[{n}] {}", r.text);
        assert_cap_detail(r.json["detail"].as_str().unwrap_or(""), &format!("[{n}] second half"));
        let g = rq(&st, "GET", &format!("/act/{path}"), &alice, vec![]).await;
        assert_eq!(g.status, StatusCode::OK, "[{n}] {}", g.text);
        assert!(
            g.json.get("a").is_some() && g.json.get("b").is_none(),
            "[{n}] the refused write left the object as it was"
        );
    }
}

async fn json_ceiling_native_verb_writes_over_the_ceiling_are_refused_and_store_nothing() {
    use crate::tests::nul_refusal_tests::Fx;
    for b in backends() {
        for atomic in [false, true] {
            let n = format!("{}/{}", b.name, if atomic { "atomic" } else { "default" });
            let f = Fx::new(b.store.clone(), atomic);
            let (this, other, third) = (f.path("o1"), f.path("o2"), f.path("o3"));
            f.seed("o1").await;
            f.seed("o2").await;
            f.seed("o3").await;
            // Control: a value under the cap is stored (the command is live and the object is writable).
            let out = f.run("o1", &format!("setbig okb {UNDER}"));
            assert_eq!(out, vec!["ok"], "[{n}] control under the cap");
            let over = MAX_JSON_OBJECTS;
            let size_line = |l: &str| {
                l.starts_with("ERR:invalid-input:")
                    || l.starts_with("ERR:object-too-large:")
                    || l.starts_with("ERR:payload-too-large:")
            };
            for (what, script) in
                [("set", format!("setbig kz {over}")), ("set-at", format!("setatbig {third} kz {over}"))]
            {
                let out = f.run("o2", &script);
                assert_eq!(out.len(), 1, "[{n}] {what}: {out:?}");
                assert!(size_line(&out[0]), "[{n}] {what}: expected a size refusal, got {:?}", out[0]);
            }
            assert!(
                f.attrs(&other).get("kz").is_none() && f.attrs(&third).get("kz").is_none(),
                "[{n}] a refused write stored its value"
            );

            // Under the count ceiling and over the parsed-size cap.
            for (what, script) in
                [("set", format!("setbig kc {OVER}")), ("set-at", format!("setatbig {third} kc {OVER}"))]
            {
                let out = f.run("o2", &script);
                assert!(
                    out.len() == 1 && out[0].starts_with("ERR:object-too-large:"),
                    "[{n}] {what} over the cap: {out:?}"
                );
                assert_cap_detail(&out[0], &format!("[{n}] {what}"));
            }
            assert!(
                f.attrs(&other).get("kc").is_none() && f.attrs(&third).get("kc").is_none(),
                "[{n}] a refused write stored its value"
            );

            // Two values under the cap each, over it together (and far under the byte limit).
            let out = f.run("o2", &format!("setbig ta {HALF}\nsetbig tb {HALF}"));
            assert_eq!(out.len(), 2, "[{n}] {out:?}");
            assert_eq!(out[0], "ok", "[{n}] the first half fits");
            assert!(
                out[1].starts_with("ERR:object-too-large:"),
                "[{n}] the second half must be refused, got {:?}",
                out[1]
            );
            assert!(f.attrs(&other).get("tb").is_none(), "[{n}] the refused half was stored");
            assert!(f.attrs(&this).get("okb").is_some(), "[{n}] control value stays stored");
        }
    }
}

#[test]
fn json_ceiling_unit_counting_and_validation_cases() {
    crate::tests::test_support::run_cases!(
        json_ceiling_values_at_the_ceiling_pass_and_one_over_is_refused,
        json_ceiling_an_empty_object_counts_as_a_value_but_not_as_an_object,
        json_ceiling_scalars_arrays_and_nested_arrays_all_count,
        json_ceiling_non_empty_objects_at_the_ceiling_pass_and_one_over_is_refused,
        json_ceiling_objects_are_counted_at_every_depth,
        json_ceiling_a_one_mib_flat_array_of_numbers_is_admitted,
        json_ceiling_a_one_mib_array_of_realistic_records_is_admitted,
        json_ceiling_still_names_a_repeated_member_first_in_a_small_document,
        json_ceiling_value_in_refuses_a_json_value_over_the_ceiling,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn json_ceiling_write_core_data_plane_and_native_cases() {
    crate::tests::test_support::run_async_cases!(
        json_ceiling_the_write_core_counts_all_property_values_together,
        json_ceiling_data_plane_put_over_the_ceiling_is_400_and_stores_nothing,
        json_ceiling_a_stored_object_at_the_ceiling_reads_back_and_writes_back,
        json_ceiling_data_plane_writes_cannot_merge_past_the_ceiling,
        json_ceiling_native_verb_writes_over_the_ceiling_are_refused_and_store_nothing,
    );
}
