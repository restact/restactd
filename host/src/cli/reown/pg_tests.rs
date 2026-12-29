#![cfg(feature = "postgres")]

use super::*;
use crate::events::EventTransport;

/// The command on PostgreSQL records the cluster's event sequence with the owner change: its mark
/// takes the sequence's epoch, which the durable-log source could never produce there.
#[test]
fn a_postgres_reown_records_the_sequence_mark() {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP a_postgres_reown_records_the_sequence_mark: RESTACT_DATABASE_URL unset");
        return;
    };
    let pg = crate::pg::test_support::connect(&url).expect("connect");
    let path = format!("rf1278cli/{}", crate::store::now_unix());
    let mut attrs = crate::store::Attrs::new();
    attrs.insert("$owner".to_string(), "bob".into());
    pg.store.put_attrs(&path, &attrs).expect("seed");
    let published = pg.event_transport.publish("rf1278cli/topic", "e", "{}", None);
    assert!(published > 0);
    let args = Args {
        from: "bob".into(),
        to: "alice".into(),
        path: path.clone(),
        subtree: false,
        dry_run: false,
        yes: true,
        json: false,
        no_secrets: true,
    };
    // execute opens its own connection, so it needs the opt-out held around it.
    let r = {
        let _env = crate::pg::test_support::allow_plaintext();
        execute(&args)
    };
    assert!(r.is_ok());
    let stored = pg.store.get_attrs(&path).expect("attrs");
    let mark = crate::store::AttrsExt::str_of(&stored, "$replay-floor").expect("the move recorded a mark").to_string();
    let (epoch, seq) = mark.rsplit_once(':').expect("epoch:seq");
    assert_eq!(epoch, "pg");
    assert!(seq.parse::<u64>().expect("seq") >= published);
    pg.store.delete_attrs(&path).ok();
}
