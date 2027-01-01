//! `publish-ephemeral` on PostgreSQL (ADR-0233 D6 to D8): one notification carries the event to every node, and
//! nothing is stored. An event is shown absent by a later one that the same receiver does get.
//!
//! A test never waits for a fixed time: [`listening`] publishes on a topic of its own until the other node hears it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use serde_json::{json, Value};

use super::events::tests::{big_bounds, conn, drain, node, scratch_nodes};
use super::test_support::StatementTap;
use crate::events::{Event, EventBus, MAX_TOPIC_BYTES};
use crate::telemetry::facade::TARGET_STORE_PG;
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::ephemeral_event_tests::{Rig, Step, EPHEMERAL, TYPING};

const ARRIVES: Duration = Duration::from_secs(60);

fn marked(m: &str) -> String {
    json!({ "m": m }).to_string()
}

/// One stream's ephemeral events of a topic.
struct Ear(Pin<Box<dyn futures_util::Stream<Item = Arc<Event>> + Send>>);

impl Ear {
    fn on(bus: &EventBus, topic: &str) -> Ear {
        Ear(Box::pin(bus.subscribe_ephemeral(topic).into_stream()))
    }

    /// Every event up to and including the one marked `last`.
    async fn until(&mut self, last: &str) -> Vec<Arc<Event>> {
        let end = tokio::time::Instant::now() + ARRIVES;
        let mut seen: Vec<Arc<Event>> = Vec::new();
        while seen.last().is_none_or(|e| mark_of(e) != last) {
            match tokio::time::timeout_at(end, self.0.next()).await {
                Ok(Some(e)) => seen.push(e),
                other => panic!("{last} did not arrive ({other:?}), after {:?}", marks(&seen)),
            }
        }
        seen
    }
}

fn mark_of(e: &Event) -> String {
    let v: Value = serde_json::from_str(&e.data).expect("the data is the JSON that was published");
    v["m"].as_str().unwrap_or_default().to_string()
}

fn marks(events: &[Arc<Event>]) -> Vec<String> {
    events.iter().map(|e| mark_of(e)).collect()
}

/// Publish on `from` until each of `to` hears it, so that their listeners are known to be up.
async fn listening(from: &EventBus, to: &[&Arc<EventBus>]) {
    for bus in to {
        let mut ear = Ear::on(bus, "pgeph/probe");
        let end = tokio::time::Instant::now() + ARRIVES;
        loop {
            from.publish_ephemeral("pgeph/probe", TYPING, &marked("PROBE"), None);
            match tokio::time::timeout(Duration::from_millis(100), ear.0.next()).await {
                Ok(e) => {
                    assert!(e.is_some(), "the channel closed");
                    break;
                }
                Err(_) => assert!(tokio::time::Instant::now() < end, "no ephemeral event reaches the node"),
            }
        }
    }
}

/// A node's bus with its listener started.
fn bus_of(pg: &crate::pg::PgBackends) -> Arc<EventBus> {
    let bus = Arc::new(EventBus::new());
    bus.set_transport(pg.event_transport.clone());
    pg.event_transport.spawn_listener(bus.clone());
    bus
}

/// An event published on one node reaches the streams of both, once each and in order, whichever node publishes. It
/// takes its number from the cluster's sequence, and no row, ledger entry or kept-event stream shows it.
#[tokio::test(flavor = "multi_thread")]
async fn pg_an_ephemeral_event_reaches_every_node_once_and_is_not_stored() {
    scratch_nodes(2, |url| async move {
        let (a, b) = (node(&url, big_bounds()), node(&url, big_bounds()));
        let (bus_a, bus_b) = (bus_of(&a), bus_of(&b));
        listening(&bus_a, &[&bus_a, &bus_b]).await;
        let mut c = conn(&url).await;
        for (who, from) in [("A", &bus_a), ("B", &bus_b)] {
            let topic = format!("pgeph/room-{who}");
            let mut ears = [Ear::on(&bus_a, &topic), Ear::on(&bus_b, &topic)];
            let mut live = [bus_a.subscribe(&topic, 0).1, bus_b.subscribe(&topic, 0).1];
            from.publish_ephemeral(&topic, TYPING, &marked("E1"), None);
            let kept = from.publish(&topic, "note", "{}").seq;
            from.publish_ephemeral(&topic, TYPING, &marked("E2"), None);
            from.publish_ephemeral(&topic, TYPING, &marked("LAST"), None);
            for (at, ear) in ["A", "B"].iter().zip(&mut ears) {
                let got = ear.until("LAST").await;
                assert_eq!(marks(&got), ["E1", "E2", "LAST"], "from {who}, on {at}: each once, in order");
                assert!(got.iter().all(|e| e.name == TYPING && e.topic == topic), "from {who}, on {at}");
                let seqs: Vec<u64> = got.iter().map(|e| e.seq).collect();
                assert!(
                    seqs[0] < kept && kept < seqs[1] && seqs[1] < seqs[2],
                    "from {who}, on {at}: the number is the cluster's: {seqs:?} around {kept}"
                );
            }
            for rx in &mut live {
                assert_eq!(drain(rx, kept).await, (false, vec![kept]), "from {who}: a kept-event stream");
            }
            let rows: Vec<String> = sqlx::query_scalar("SELECT name FROM event_log WHERE topic = $1")
                .bind(&topic)
                .fetch_all(&mut c)
                .await
                .expect("rows");
            assert_eq!(rows, ["note"], "from {who}: only the kept event is stored");
        }
        let (n_rows, held): (i64, i64) =
            sqlx::query_as("SELECT n_rows, (SELECT count(*) FROM event_log) FROM event_log_ledger")
                .fetch_one(&mut c)
                .await
                .expect("ledger");
        assert_eq!((n_rows, held), (2, 2), "the ledger counts the two kept events");
    })
    .await;
}

/// `unit` repeated to exactly `bytes` bytes.
fn filled(unit: &str, bytes: usize) -> String {
    let n = bytes / unit.len();
    unit.repeat(n) + &"x".repeat(bytes - n * unit.len())
}

/// JSON data of exactly 4096 bytes, made of `unit` as it is written in JSON.
fn full_data(mark: &str, unit: &str) -> String {
    let room = 4096 - json!({"m": mark, "p": ""}).to_string().len();
    let written = serde_json::to_string(unit).unwrap().len() - 2;
    let p = unit.repeat(room / written) + &"x".repeat(room % written);
    let data = json!({"m": mark, "p": p}).to_string();
    assert_eq!(data.len(), 4096);
    data
}

/// The largest topic, name and data fit one notification together, with a number of 19 digits, and arrive byte for
/// byte. The limit counts bytes on the wire, so text of several bytes a character and text that an encoding would
/// escape are the hard cases.
#[tokio::test(flavor = "multi_thread")]
async fn pg_the_largest_ephemeral_event_fits_one_notification() {
    scratch_nodes(2, |url| async move {
        let (a, b) = (node(&url, big_bounds()), node(&url, big_bounds()));
        let (bus_a, bus_b) = (bus_of(&a), bus_of(&b));
        listening(&bus_a, &[&bus_b]).await;
        let mut c = conn(&url).await;
        sqlx::query("SELECT setval('event_log_seq_seq', 9223372036854770000)").execute(&mut c).await.expect("setval");
        for (what, unit) in [
            ("plain", "a"),
            ("four bytes a character", "\u{1F600}"),
            ("quotes and backslashes", "\"\\"),
            ("the separators an encoding may use", "|,: '$"),
        ] {
            let (topic, name) = (filled(unit, MAX_TOPIC_BYTES), filled(unit, 128));
            let mut ear = Ear::on(&bus_b, &topic);
            let data = full_data("BIG", unit);
            bus_a.publish_ephemeral(&topic, &name, &data, None);
            bus_a.publish_ephemeral(&topic, TYPING, &marked("AFTER"), None);
            let got = ear.until("AFTER").await;
            assert_eq!(marks(&got), ["BIG", "AFTER"], "{what}: {:?}", a.event_transport.publish_errors());
            assert_eq!((got[0].topic == topic, got[0].name == name), (true, true), "{what}: the topic and the name");
            assert!(got[0].data == data, "{what}: the data arrives as it was published");
            assert!(got[0].seq > 9_223_372_036_854_770_000, "{what}: control: the number has 19 digits");
        }
    })
    .await;
}

/// A deletion on another node after the caller's mark drops the event; one before the mark does not. An isolated run
/// hands its events over under the mark it started with.
#[tokio::test(flavor = "multi_thread")]
async fn pg_an_ephemeral_event_is_not_sent_past_a_deletion_on_another_node() {
    scratch_nodes(2, |url| async move {
        let (a, b) = (node(&url, big_bounds()), node(&url, big_bounds()));
        let (bus_a, bus_b) = (bus_of(&a), bus_of(&b));
        listening(&bus_a, &[&bus_b]).await;
        let mut ear = Ear::on(&bus_b, "pgeph/gone");
        let mark = || Some(bus_a.replay_mark().expect("the cluster's mark").1);
        let before = mark();
        bus_a.publish_ephemeral("pgeph/gone", TYPING, &marked("E1"), before);
        let set = Arc::new(crate::policy::PreDeleteRead::from_atoms(vec![]));
        bus_b.publish_delete("pgeph/gone", "onDelete", "{}", set);
        bus_a.publish_ephemeral("pgeph/gone", TYPING, &marked("STALE"), before);
        bus_a.publish_ephemeral("pgeph/gone", TYPING, &marked("LAST"), mark());
        assert_eq!(marks(&ear.until("LAST").await), ["E1", "LAST"]);
    })
    .await;
}

/// The database a URL names, and the sessions of it that listen.
fn db_name(url: &str) -> &str {
    url.split('?').next().unwrap().rsplit('/').next().unwrap()
}

async fn listeners(admin: &mut sqlx::PgConnection, db: &str) -> Vec<i32> {
    sqlx::query_scalar("SELECT pid FROM pg_stat_activity WHERE datname = $1 AND query ILIKE 'LISTEN%'")
        .bind(db)
        .fetch_all(admin)
        .await
        .expect("sessions")
}

/// While a node's listening connection is down it misses the ephemeral events: they do not come later and no gap says
/// so. It still gets the kept ones, and the next ephemeral event once it listens again.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_cut_listener_misses_ephemeral_events_and_hears_the_next() {
    scratch_nodes(2, |url| async move {
        let (a, b) = (node(&url, big_bounds()), node(&url, big_bounds()));
        let (bus_a, bus_b) = (bus_of(&a), bus_of(&b));
        listening(&bus_a, &[&bus_a, &bus_b]).await;
        let topic = "pgeph/cut";
        let mut ears = [Ear::on(&bus_a, topic), Ear::on(&bus_b, topic)];
        let mut live = [bus_a.subscribe(topic, 0).1, bus_b.subscribe(topic, 0).1];

        // One connection for each publish below. The pool takes a used one back in its own time, and can open no other.
        let pool = a.event_transport.backend().pool();
        let mut ready = [pool.acquire().await.expect("a connection"), pool.acquire().await.expect("a second")];
        for c in &mut ready {
            c.return_to_pool().await;
        }

        // From another database: no new session may open on this one, so no node listens until that is undone.
        let mut admin = conn(&std::env::var("RESTACT_DATABASE_URL").expect("the test database")).await;
        let db = db_name(&url).to_string();
        let allow = |on: bool| sqlx::AssertSqlSafe(format!("ALTER DATABASE {db} ALLOW_CONNECTIONS {on}"));
        sqlx::query(allow(false)).execute(&mut admin).await.expect("close the database");
        let cut = listeners(&mut admin, &db).await;
        assert!(cut.len() >= 2, "both nodes' listening sessions are found: {cut:?}");
        sqlx::query("SELECT pg_terminate_backend(pid) FROM unnest($1::int[]) AS pid")
            .bind(&cut)
            .execute(&mut admin)
            .await
            .expect("cut them");
        let end = tokio::time::Instant::now() + ARRIVES;
        while !listeners(&mut admin, &db).await.is_empty() {
            assert!(tokio::time::Instant::now() < end, "the sessions did not end");
            tokio::task::yield_now().await;
        }

        bus_a.publish_ephemeral(topic, TYPING, &marked("MISSED"), None);
        let kept = bus_a.publish(topic, "note", "{}").seq;
        assert!(kept > 0, "control: the publishing connection works: {:?}", a.event_transport.publish_errors());
        sqlx::query(allow(true)).execute(&mut admin).await.expect("open the database");
        listening(&bus_a, &[&bus_a, &bus_b]).await;
        bus_a.publish_ephemeral(topic, TYPING, &marked("LATER"), None);
        for (at, (ear, rx)) in ["A", "B"].iter().zip(ears.iter_mut().zip(&mut live)) {
            assert_eq!(marks(&ear.until("LATER").await), ["LATER"], "on {at}");
            assert_eq!(drain(rx, kept).await, (false, vec![kept]), "on {at}: the kept event, and no gap");
        }
    })
    .await;
}

/// A lost connection that the driver restores by itself: the kept event stored meanwhile arrives with no later event to
/// bring it, and once. The ephemeral one is missed, and no gap says so.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_connection_the_driver_restores_still_brings_the_kept_events() {
    scratch_nodes(2, |url| async move {
        let line = StatementTap::new(&url);
        let (a, b) = (node(&url, big_bounds()), node(&line.url, big_bounds()));
        let (bus_a, bus_b) = (bus_of(&a), bus_of(&b));
        listening(&bus_a, &[&bus_b]).await;
        let topic = "pgeph/restored";
        let (mut ear, mut live) = (Ear::on(&bus_b, topic), bus_b.subscribe(topic, 0).1);
        line.take("");
        let kept = {
            let _down = line.cut();
            bus_a.publish_ephemeral(topic, TYPING, &marked("MISSED"), None);
            bus_a.publish(topic, "note", "{}").seq
        };
        assert!(kept > 0, "control: the other node stored it: {:?}", a.event_transport.publish_errors());
        assert_eq!(drain(&mut live, kept).await, (false, vec![kept]), "the kept event, and no gap");
        assert!(!line.take("LISTEN").is_empty(), "control: the node had to listen again");
        let next = bus_a.publish(topic, "note", "{}").seq;
        bus_a.publish_ephemeral(topic, TYPING, &marked("LATER"), None);
        assert_eq!(drain(&mut live, next).await, (false, vec![next]), "the first one does not come twice");
        assert_eq!(marks(&ear.until("LATER").await), ["LATER"], "the ephemeral event is missed for good");
    })
    .await;
}

/// A node over `pg` with the HTTP front and the publishing verb of the in-process tests, and one read permit.
fn rig_on(pg: &crate::pg::PgBackends) -> Rig {
    let transport = pg.event_transport.clone();
    let rig = Rig::one_permit_over(pg.store.clone(), |e| e.event_bus().set_transport(transport));
    pg.event_transport.spawn_listener(rig.bus());
    rig
}

/// When the event cannot be sent the verb's call succeeds, the log has a line without the event's data, and the next
/// one goes out.
#[tokio::test(flavor = "multi_thread")]
async fn pg_a_failed_send_is_logged_and_the_call_succeeds() {
    use tracing_subscriber::layer::SubscriberExt as _;
    scratch_nodes(1, |url| async move {
        let pg = node(&url, big_bounds());
        let rig = rig_on(&pg);
        listening(&rig.bus(), &[&rig.bus()]).await;
        let t = rig.topic("room").await;
        let mut ear = Ear::on(&rig.bus(), &t);
        let mut c = conn(&url).await;
        // Both kinds of event lock the ledger's row before they take a number.
        sqlx::query("ALTER TABLE event_log_ledger RENAME TO ledger_away").execute(&mut c).await.expect("rename");
        assert_eq!(rig.bus().publish(&t, "note", "{}").seq, 0, "control: a publish fails now");
        let layer = CaptureLayer::new();
        {
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
            tracing::callsite::rebuild_interest_cache();
            assert_eq!(rig.say(EPHEMERAL, &t, TYPING, &marked("NOT-SENT")), "", "the call succeeds");
        }
        let warned: BTreeSet<String> = layer
            .events()
            .into_iter()
            .filter(|e| e.level == "WARN" && e.target == TARGET_STORE_PG)
            .filter_map(|e| e.fields.get("message").cloned())
            .collect();
        assert!(!warned.is_empty(), "no line says that the event was not sent");
        assert!(!layer.all_text().contains("NOT-SENT"), "the log holds the event's data");
        sqlx::query("ALTER TABLE ledger_away RENAME TO event_log_ledger").execute(&mut c).await.expect("rename back");
        rig.ephemeral(&t, "SENT");
        assert_eq!(marks(&ear.until("SENT").await), ["SENT"]);
    })
    .await;
}

/// An event that waits for a stream on one node while the topic is deleted, or its readers change, on the other is
/// dropped when the stream takes it, before that node has heard of the change any other way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_a_waiting_ephemeral_event_is_judged_by_what_the_other_node_did() {
    scratch_nodes(2, |url| async move {
        let (a, b) = (node(&url, big_bounds()), node(&url, big_bounds()));
        let (here, there) = (rig_on(&a), rig_on(&b));
        listening(&here.bus(), &[&there.bus()]).await;
        let cases: [&[Step]; 3] = [&[], &[Step::Delete, Step::Create], &[Step::Narrow, Step::Restore]];
        for (i, steps) in cases.into_iter().enumerate() {
            let t = here.topic(&format!("room{i}")).await;
            let mut bob = there.open(&format!("{t}?ephemeral=1")).await;
            bob.judged(&there, &t).await;
            here.ephemeral(&t, "WAITED");
            let end = tokio::time::Instant::now() + ARRIVES;
            while there.bus().ephemeral_channel(&t).expect("the stream's channel").waiting == 0 {
                assert!(tokio::time::Instant::now() < end, "{steps:?}: the event never reached the other node");
                tokio::task::yield_now().await;
            }
            for s in steps {
                here.step(&t, *s).await;
            }
            bob.judged(&there, &t).await;
            here.ephemeral(&t, "AFTER");
            bob.until(&["AFTER"]).await;
            assert_eq!(bob.has("WAITED"), steps.is_empty(), "{steps:?}: {:?}", bob.marks(TYPING));
            assert!(!bob.frames.iter().any(|f| f.event == TYPING && f.id.is_some()), "{steps:?}: an id was sent");
        }
    })
    .await;
}
