//! `Store::get_rule` is `rule_of` what `get_attrs` answers at that moment, on every backend, and fails where it fails.

use serde_json::{json, Value};

use super::{rule_of, Attrs, FsStore, Store};
use crate::tests::grants_tests::{backends, uniq};

fn record(members: &[(&str, Value)]) -> Attrs {
    members.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

fn policy(v: Value) -> Value {
    json!(v.to_string())
}

#[test]
fn a_rule_is_cut_from_the_record_as_stored() {
    let others = [("m", json!(["bob"])), ("p", json!("carol")), ("ids", json!(["a", "b"])), ("policy", json!("x"))];
    let with = |own: &[(&str, Value)]| {
        let mut r = record(&others);
        r.extend(record(own));
        r
    };
    let owner = ("$owner", json!("alice"));
    let of = |lists: Value| ("$policy", policy(lists));
    // The record, and the names its rule holds.
    let table: Vec<(&str, Attrs, Vec<&str>)> = vec![
        ("no policy", with(std::slice::from_ref(&owner)), vec![]),
        ("plain", with(&[owner.clone(), of(json!({"read": ["public"]}))]), vec!["$owner", "$policy"]),
        ("no owner", with(&[of(json!({"inherit": true}))]), vec!["$policy"]),
        ("read", with(&[owner.clone(), of(json!({"read": ["prop:m"]}))]), vec!["$owner", "$policy", "m"]),
        ("write", with(&[of(json!({"write": ["prop:m"]}))]), vec!["$policy", "m"]),
        ("delete", with(&[of(json!({"delete": ["prop:p"]}))]), vec!["$policy", "p"]),
        ("list", with(&[of(json!({"read": ["prop:p"], "list": ["prop:m"]}))]), vec!["$policy", "m", "p"]),
        ("publish", with(&[of(json!({"publish": ["prop:m"]}))]), vec!["$policy", "m"]),
        ("not stored", with(&[of(json!({"read": ["prop:gone"]}))]), vec!["$policy"]),
        ("escaped", with(&[("$policy", json!("{\"read\":[\"pro\\u0070:m\"]}"))]), vec!["$policy", "m"]),
        ("malformed", with(&[owner.clone(), ("$policy", json!("{not json"))]), vec!["$owner", "$policy"]),
        (
            "seeded",
            with(&[owner.clone(), of(json!({"inherit": true})), ("$seeded", json!("1"))]),
            vec!["$owner", "$policy", "$seeded"],
        ),
        (
            "seeded, named",
            with(&[of(json!({"write": ["prop:m"]})), ("$seeded", json!("1"))]),
            vec!["$policy", "$seeded", "m"],
        ),
        ("no text", with(&[("$owner", json!(7)), ("$policy", json!({"read": ["prop:m"]}))]), vec!["$owner", "$policy"]),
    ];
    for b in backends() {
        let path = format!("{}/f", uniq("rule"));
        assert_eq!(b.store.get_rule(&path).unwrap(), Attrs::new(), "{}: nothing stored", b.name);
        for (what, stored, names) in &table {
            b.store.put_attrs(&path, stored).unwrap();
            for turn in ["first", "again"] {
                let rule = b.store.get_rule(&path).unwrap();
                assert_eq!(rule.keys().collect::<Vec<_>>(), *names, "{} {what} {turn}", b.name);
                assert_eq!(rule, rule_of(&b.store.get_attrs(&path).unwrap()), "{} {what} {turn}", b.name);
            }
        }
        b.store.delete_attrs(&path).unwrap();
        assert_eq!(b.store.get_rule(&path).unwrap(), Attrs::new(), "{}: deleted", b.name);
    }
}

/// Every write is seen by the next read, also where nothing but one letter of the file differs.
#[test]
fn each_write_is_seen_at_once() {
    for b in backends() {
        let path = format!("{}/f", uniq("rule"));
        let turns = if b.name == "postgres" { 20 } else { 200 };
        for i in 0..turns {
            let reader = if i % 2 == 0 { "sub:a" } else { "sub:b" };
            let stored = record(&[("$owner", json!("alice")), ("$policy", policy(json!({"read": [reader]})))]);
            if i % 3 == 0 {
                b.store.put_attrs_batch(&[(path.clone(), stored.clone())]).unwrap();
            } else {
                b.store.put_attrs(&path, &stored).unwrap();
            }
            assert_eq!(b.store.get_rule(&path).unwrap(), stored, "{} turn {i}", b.name);
            if i % 7 == 0 {
                b.store.delete_attrs(&path).unwrap();
                assert!(b.store.get_rule(&path).unwrap().is_empty(), "{} turn {i}: deleted", b.name);
            }
        }
    }
}

/// A second handle on the directory, as an isolation worker has, writes where the first one has read.
#[test]
fn a_write_through_another_handle_is_seen() {
    let dir = tempfile::tempdir().unwrap();
    let (reader, writer) = (FsStore::open(dir.path()).unwrap(), FsStore::open(dir.path()).unwrap());
    for i in 0..100 {
        let who = if i % 2 == 0 { "sub:a" } else { "sub:b" };
        let stored = record(&[("$policy", policy(json!({"read": [who]})))]);
        writer.put_attrs("f", &stored).unwrap();
        assert_eq!(reader.get_rule("f").unwrap(), stored, "turn {i}");
    }
}

#[test]
fn a_damaged_or_unreadable_file_is_an_error_after_a_good_read_too() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(dir.path()).unwrap();
    let everyone = ("$policy", policy(json!({"read": ["public"]})));
    let stored = record(&[("$owner", json!("alice")), everyone, ("z", json!([1]))]);
    let good = serde_json::to_string(&stored).unwrap();
    let damaged = [
        String::new(),
        "{".to_string(),
        good[..good.len() - 1].to_string(),
        good.replace("[1]", "[1,]"),
        good.replace("[1]", "[01]"),
        format!("{good}x"),
        "[]".to_string(),
        "null".to_string(),
    ];
    for bytes in &damaged {
        s.put_attrs("f", &stored).unwrap();
        assert_eq!(s.get_rule("f").unwrap().len(), 2);
        s.damage_state("f", bytes.as_bytes());
        let whole = s.get_attrs("f").expect_err("control: the whole read refuses");
        for _ in 0..2 {
            assert_eq!(s.get_rule("f").expect_err(bytes).to_string(), whole.to_string(), "{bytes}");
        }
    }
    s.damage_state("f", good.as_bytes());
    s.get_rule("f").unwrap();
    let file = s.state_path("f");
    // A kept rule is used while the change time stands, and that may move in clock ticks: repeat until it has moved.
    let changed = || std::fs::metadata(&file).map(|m| (m.ctime(), m.ctime_nsec())).unwrap();
    let (before, deadline) = (changed(), Instant::now() + Duration::from_secs(10));
    while changed() == before {
        assert!(Instant::now() < deadline, "the change time never moved");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    // The superuser reads it still.
    if std::fs::read(&file).is_err() {
        assert_eq!(s.get_rule("f").expect_err("unreadable").kind(), std::io::ErrorKind::PermissionDenied);
    }
}

/// A folder read again and again is parsed once; how many files are held open is bounded, and the one in use stays.
#[test]
fn a_rule_in_use_is_parsed_once_among_many() {
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(dir.path()).unwrap();
    let stored = record(&[("$policy", policy(json!({"read": ["public"]}))), ("ids", json!(vec!["x"; 100]))]);
    for i in 0..100 {
        s.put_attrs(&format!("o{i}"), &stored).unwrap();
    }
    s.put_attrs("hot", &stored).unwrap();
    s.get_rule("hot").unwrap();
    let before = s.values_built();
    for i in 0..100 {
        s.get_rule(&format!("o{i}")).unwrap();
        s.get_rule("hot").unwrap();
    }
    assert_eq!(s.values_built() - before, 100 * stored.len(), "the hot record was parsed again");
    assert_eq!(s.rule_files.len(), super::rule_files::MAX_HELD);
    // A rule with a long member list is not held.
    let members: Vec<String> = (0..20_000).map(|i| format!("user-{i}")).collect();
    let long = record(&[("$policy", policy(json!({"read": ["prop:m"]}))), ("m", json!(members))]);
    s.put_attrs("hot", &long).unwrap();
    assert_eq!(s.get_rule("hot").unwrap(), long);
    assert_eq!(s.rule_files.len(), super::rule_files::MAX_HELD - 1);
}
