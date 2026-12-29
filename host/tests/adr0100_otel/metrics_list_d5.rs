//! The committed metric list agrees with the independent D5 transcription.

use crate::c9_d5::D5;

use std::collections::BTreeSet;

use serde_json::Value;

/// D5 admits this label, and the host never sends it: the slot counter does not know the tier.
const ADMITTED_NOT_SENT: (&str, &str) = ("restact.invoke.inflight", "restact.verb.tier");

/// Recorded by the webhook verifier; D5 does not list them.
const OUTSIDE_D5: [&str; 2] = ["restact.webhook.audit.dropped", "restact.webhook.deliveries"];

fn keys<'a>(labels: &'a [Value], only_always: bool) -> BTreeSet<&'a str> {
    labels
        .iter()
        .filter(|l| !only_always || l["always"].as_bool().expect("always is a bool"))
        .map(|l| l["key"].as_str().expect("key"))
        .collect()
}

#[test]
fn metric_list_agrees_with_d5() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/operate/metrics.json");
    let text = std::fs::read_to_string(&path).expect("read docs/operate/metrics.json; run make metrics-list");
    let doc: Value = serde_json::from_str(&text).expect("metrics.json is JSON");
    let rows = doc["metrics"].as_array().expect("metrics is an array");
    for want in D5 {
        let row = rows.iter().find(|r| r["name"] == want.name).unwrap_or_else(|| panic!("{} is not listed", want.name));
        let kind = if want.d5_type == "updown" { "up-down-counter" } else { want.d5_type };
        assert_eq!(row["type"], kind, "{}", want.name);
        let labels = row["labels"].as_array().expect("labels is an array");
        let sent = want.keys.iter().copied().filter(|k| (want.name, *k) != ADMITTED_NOT_SENT).collect();
        assert_eq!(keys(labels, false), sent, "{} keys", want.name);
        // D5 requires at least these; the list marks every label the code always sends.
        let always = keys(labels, true);
        assert!(want.required.iter().all(|k| always.contains(k)), "{} always keys: {always:?}", want.name);
    }
    let extra: BTreeSet<&str> =
        rows.iter().map(|r| r["name"].as_str().expect("name")).filter(|n| !D5.iter().any(|d| d.name == *n)).collect();
    assert_eq!(extra, BTreeSet::from(OUTSIDE_D5));
    assert_eq!(rows.len(), D5.len() + OUTSIDE_D5.len(), "no metric is listed twice");
}
