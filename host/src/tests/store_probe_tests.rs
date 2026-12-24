//! ADR-0118 D3, step 1b-i: `Store::probe_foreign_descendant(prefix, owner, bound)`, the
//! foreign-descendant probe, on the Mem and Fs stores. `prefix` is X without a trailing slash;
//! `owner` is the writer's subject (`None` = no owner to compare, every descendant is foreign);
//! `bound` is K. The PostgreSQL override is covered by `pg_a_ancestry_*` in `pg/store.rs`.

use std::collections::BTreeMap;

use crate::store::{FsStore, MemStore, Probe, Store};

fn put(s: &dyn Store, path: &str, owner: Option<&str>) {
    let mut a = BTreeMap::new();
    a.insert("k".to_string(), serde_json::Value::from("v".to_string()));
    if let Some(o) = owner {
        a.insert("$owner".to_string(), serde_json::Value::from(o.to_string()));
    }
    s.put_attrs(path, &a).unwrap();
}

fn probe(s: &dyn Store, prefix: &str, owner: Option<&str>, bound: usize) -> Probe {
    s.probe_foreign_descendant(prefix, owner, bound).unwrap()
}

fn is_none(p: &Probe) -> bool {
    matches!(p, Probe::None)
}

/// Run one body against both stores.
fn on_both(body: impl Fn(&dyn Store)) {
    body(&MemStore::new());
    let dir = tempfile::tempdir().unwrap();
    body(&FsStore::open(dir.path()).unwrap());
}

fn probe_default_bound_is_ten_thousand() {
    assert_eq!(crate::store::FOREIGN_DESCENDANT_BOUND, 10_000);
}

fn probe_no_descendants_is_none() {
    on_both(|s| {
        assert!(is_none(&probe(s, "ws", Some("alice"), 100)));
        put(s, "other/x", Some("bob"));
        assert!(is_none(&probe(s, "ws", Some("alice"), 100)));
    });
}

fn probe_own_descendants_only_is_none() {
    on_both(|s| {
        put(s, "ws/a", Some("alice"));
        put(s, "ws/b/c", Some("alice"));
        assert!(is_none(&probe(s, "ws", Some("alice"), 100)));
    });
}

fn probe_one_foreign_descendant_reports_path_and_owner() {
    on_both(|s| {
        put(s, "ws/a", Some("alice"));
        put(s, "ws/b", Some("bob"));
        match probe(s, "ws", Some("alice"), 100) {
            Probe::Foreign { path, owner } => {
                assert_eq!(path, "ws/b");
                assert!(format!("{owner:?}").contains("bob"), "owner: {owner:?}");
            }
            other => panic!("expected Foreign, got {other:?}"),
        }
    });
}

fn probe_foreign_row_after_many_own_rows_is_found() {
    on_both(|s| {
        for i in 0..30 {
            put(s, &format!("ws/a{i:03}"), Some("alice"));
        }
        put(s, "ws/z", Some("bob"));
        match probe(s, "ws", Some("alice"), 100) {
            Probe::Foreign { path, .. } => assert_eq!(path, "ws/z"),
            other => panic!("expected Foreign, got {other:?}"),
        }
    });
}

fn probe_ownerless_descendant_is_foreign() {
    on_both(|s| {
        put(s, "ws/a", None);
        assert!(matches!(probe(s, "ws", Some("alice"), 100), Probe::Foreign { .. }));
    });
}

fn probe_anonymous_owned_descendant_is_foreign() {
    on_both(|s| {
        put(s, "ws/a", Some("anonymous"));
        assert!(matches!(probe(s, "ws", Some("alice"), 100), Probe::Foreign { .. }));
    });
}

fn probe_anonymous_owned_is_foreign_even_to_a_writer_whose_sub_is_anonymous() {
    on_both(|s| {
        put(s, "ws/a", Some("anonymous"));
        assert!(matches!(probe(s, "ws", Some("anonymous"), 100), Probe::Foreign { .. }));
    });
    on_both(|s| {
        put(s, "ws/a", None);
        assert!(matches!(probe(s, "ws", Some("anonymous"), 100), Probe::Foreign { .. }));
    });
}

fn probe_without_an_owner_treats_every_descendant_as_foreign() {
    on_both(|s| {
        put(s, "ws/a", Some("alice"));
        assert!(matches!(probe(s, "ws", None, 100), Probe::Foreign { .. }));
    });
}

fn probe_the_prefix_itself_is_not_a_descendant() {
    on_both(|s| {
        put(s, "ws", Some("bob"));
        assert!(is_none(&probe(s, "ws", Some("alice"), 100)));
    });
}

fn probe_sibling_prefixes_are_not_descendants() {
    on_both(|s| {
        for p in ["ws-a", "wsx", "ws.x", "ws0", "WS/a", "w/a"] {
            put(s, p, Some("bob"));
            put(s, &format!("{p}/child"), Some("bob"));
        }
        assert!(is_none(&probe(s, "ws", Some("alice"), 100)));
    });
}

fn probe_matches_percent_underscore_and_backslash_literally() {
    on_both(|s| {
        // Look-alikes that an unescaped LIKE would match.
        put(s, "1000/y", Some("bob"));
        put(s, "axb/y", Some("bob"));
        put(s, "ab/y", Some("bob"));
        assert!(is_none(&probe(s, "100%", Some("alice"), 100)));
        assert!(is_none(&probe(s, "a_b", Some("alice"), 100)));
        assert!(is_none(&probe(s, "a\\b", Some("alice"), 100)));
        // The literal characters do match.
        for (prefix, child) in [("100%", "100%/c"), ("a_b", "a_b/c"), ("a\\b", "a\\b/c")] {
            put(s, child, Some("bob"));
            match probe(s, prefix, Some("alice"), 100) {
                Probe::Foreign { path, .. } => assert_eq!(path, child),
                other => panic!("{prefix}: expected Foreign, got {other:?}"),
            }
        }
    });
}

fn probe_own_rows_up_to_the_bound_minus_one_are_none() {
    on_both(|s| {
        for i in 0..4 {
            put(s, &format!("ws/a{i}"), Some("alice"));
        }
        assert!(is_none(&probe(s, "ws", Some("alice"), 5)));
    });
}

fn probe_more_own_rows_than_the_bound_reaches_it() {
    on_both(|s| {
        for i in 0..6 {
            put(s, &format!("ws/a{i}"), Some("alice"));
        }
        assert!(matches!(probe(s, "ws", Some("alice"), 5), Probe::BoundReached));
    });
}

fn probe_a_foreign_row_past_the_bound_is_not_reached() {
    on_both(|s| {
        for i in 0..6 {
            put(s, &format!("ws/a{i}"), Some("alice"));
        }
        put(s, "ws/z", Some("bob"));
        assert!(matches!(probe(s, "ws", Some("alice"), 5), Probe::BoundReached));
    });
}

fn probe_exactly_the_bound_of_own_rows_reaches_it() {
    on_both(|s| {
        for i in 0..5 {
            put(s, &format!("ws/a{i}"), Some("alice"));
        }
        assert!(matches!(probe(s, "ws", Some("alice"), 5), Probe::BoundReached));
    });
}

/// Bench for the bound (ADR-0118 D3): one probe walking K own rows. Run with
/// `--ignored --nocapture`; it prints the time and asserts nothing about it.
#[test]
#[ignore]
fn probe_bench_ten_thousand_own_rows() {
    on_both(|s| {
        for i in 0..crate::store::FOREIGN_DESCENDANT_BOUND {
            put(s, &format!("ws/a{i:05}"), Some("alice"));
        }
        let t = std::time::Instant::now();
        let p = probe(s, "ws", Some("alice"), crate::store::FOREIGN_DESCENDANT_BOUND);
        eprintln!("BENCH probe K=10000: {:?} -> {p:?}", t.elapsed());
    });
}

fn probe_300_own_rows_then_a_foreign_one_is_found() {
    on_both(|s| {
        for i in 0..300 {
            put(s, &format!("ws/a{i:04}"), Some("alice"));
        }
        put(s, "ws/z", Some("bob"));
        match probe(s, "ws", Some("alice"), 10_000) {
            Probe::Foreign { path, .. } => assert_eq!(path, "ws/z"),
            other => panic!("expected Foreign, got {other:?}"),
        }
    });
}

fn probe_never_reads_more_rows_than_the_bound() {
    let m = MemStore::new();
    for i in 0..9 {
        put(&m, &format!("ws/a{i}"), Some("alice"));
    }
    let before = m.read_calls();
    assert!(matches!(probe(&m, "ws", Some("alice"), 5), Probe::BoundReached));
    assert_eq!(m.read_calls() - before, 5);

    let dir = tempfile::tempdir().unwrap();
    let f = FsStore::open(dir.path()).unwrap();
    for i in 0..9 {
        put(&f, &format!("ws/a{i}"), Some("alice"));
    }
    let before = f.read_calls();
    assert!(matches!(probe(&f, "ws", Some("alice"), 5), Probe::BoundReached));
    assert_eq!(f.read_calls() - before, 5);
}

fn probe_an_internal_prefix_is_refused() {
    on_both(|s| {
        let e = s.probe_foreign_descendant("@shared", Some("alice"), 100).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    });
}

fn probe_fs_sees_a_commit_by_another_store_on_the_same_directory() {
    let dir = tempfile::tempdir().unwrap();
    let a = FsStore::open(dir.path()).unwrap();
    let b = FsStore::open(dir.path()).unwrap();
    put(&a, "ws/mine", Some("alice"));
    assert!(is_none(&probe(&a, "ws", Some("alice"), 100)));
    put(&b, "ws/q", Some("bob"));
    match probe(&a, "ws", Some("alice"), 100) {
        Probe::Foreign { path, .. } => assert_eq!(path, "ws/q"),
        other => panic!("A must see B's commit, got {other:?}"),
    }
    // And the reverse direction.
    put(&a, "ws/r", Some("carol"));
    assert!(matches!(probe(&b, "ws", Some("bob"), 100), Probe::Foreign { .. }));
    assert!(is_none(&probe(&b, "other", Some("bob"), 100)));
    put(&a, "other/x", Some("bob"));
    assert!(is_none(&probe(&b, "other", Some("bob"), 100)));
    put(&a, "other/y", Some("dave"));
    assert!(matches!(probe(&b, "other", Some("bob"), 100), Probe::Foreign { path, .. } if path == "other/y"));
}

fn probe_fs_a_corrupt_index_is_an_error_not_empty() {
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(dir.path()).unwrap();
    put(&s, "ws/a", Some("bob"));
    std::fs::write(dir.path().join("objects.log"), b"{ not json").unwrap();
    assert!(s.probe_foreign_descendant("ws", Some("alice"), 100).is_err());
}

fn probe_fs_an_unreadable_index_is_an_error_not_empty() {
    use std::os::unix::fs::PermissionsExt;
    // A directory in place of the file is unreadable even for root.
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(dir.path()).unwrap();
    put(&s, "ws/a", Some("bob"));
    let idx = dir.path().join("objects.log");
    std::fs::remove_file(&idx).unwrap();
    std::fs::create_dir(&idx).unwrap();
    assert!(s.probe_foreign_descendant("ws", Some("alice"), 100).is_err());
    std::fs::remove_dir(&idx).unwrap();
    std::fs::write(&idx, crate::object_log::encode(&["ws/a"]).unwrap()).unwrap();
    // Mode 000 (not enforced against root).
    if !rustix::process::geteuid().is_root() {
        std::fs::set_permissions(&idx, std::fs::Permissions::from_mode(0o000)).unwrap();
        let r = s.probe_foreign_descendant("ws", Some("alice"), 100);
        std::fs::set_permissions(&idx, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(r.is_err());
    }
}

fn probe_fs_a_missing_index_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let s = FsStore::open(dir.path()).unwrap();
    assert!(is_none(&probe(&s, "ws", Some("alice"), 100)));
}

#[test]
fn probe_ownership_and_prefix_matching() {
    crate::tests::test_support::run_cases!(
        probe_default_bound_is_ten_thousand,
        probe_no_descendants_is_none,
        probe_own_descendants_only_is_none,
        probe_one_foreign_descendant_reports_path_and_owner,
        probe_foreign_row_after_many_own_rows_is_found,
        probe_ownerless_descendant_is_foreign,
        probe_anonymous_owned_descendant_is_foreign,
        probe_anonymous_owned_is_foreign_even_to_a_writer_whose_sub_is_anonymous,
        probe_without_an_owner_treats_every_descendant_as_foreign,
        probe_the_prefix_itself_is_not_a_descendant,
        probe_sibling_prefixes_are_not_descendants,
        probe_matches_percent_underscore_and_backslash_literally,
    );
}

#[test]
fn probe_bound_limits_and_internal_prefixes() {
    crate::tests::test_support::run_cases!(
        probe_own_rows_up_to_the_bound_minus_one_are_none,
        probe_more_own_rows_than_the_bound_reaches_it,
        probe_a_foreign_row_past_the_bound_is_not_reached,
        probe_exactly_the_bound_of_own_rows_reaches_it,
        probe_300_own_rows_then_a_foreign_one_is_found,
        probe_never_reads_more_rows_than_the_bound,
        probe_an_internal_prefix_is_refused,
    );
}

#[test]
fn probe_fs_index_visibility_and_corruption() {
    crate::tests::test_support::run_cases!(
        probe_fs_sees_a_commit_by_another_store_on_the_same_directory,
        probe_fs_a_corrupt_index_is_an_error_not_empty,
        probe_fs_an_unreadable_index_is_an_error_not_empty,
        probe_fs_a_missing_index_is_empty,
    );
}
