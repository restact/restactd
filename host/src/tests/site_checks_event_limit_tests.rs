//! Checks on events hold at most half of the read permits, so reads still answer while hooks are slow (ADR-0175).
//!
//! cargo test -p restactd --lib site_checks_event_limit
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use tokio::task::JoinHandle;

use crate::read_limiter::ReadLimiter;
use crate::site_checks::Scope;
use crate::store::MemStore;
use crate::tests::sec_principal_tests::stock;
use crate::tests::site_checks_event_tests::*;
use crate::tests::site_checks_support::*;
use crate::HostBuilder;

/// How long a read waits for a permit here.
const WAIT: Duration = Duration::from_secs(1);
/// Long enough for every stream to reach the permit it waits for.
const SETTLE: Duration = Duration::from_millis(300);
const OTHER: &str = "club/other";
const UNCOVERED: &str = "open/room";

/// Holds the hook of every marked event until it is opened, and counts those inside.
#[derive(Clone, Default)]
struct Dam(Arc<(Mutex<(usize, bool)>, Condvar)>);

impl Dam {
    fn hold(&self) {
        let (state, opened) = &*self.0;
        let mut s = state.lock().unwrap();
        s.0 += 1;
        let (mut s, _) = opened.wait_timeout_while(s, Duration::from_secs(30), |s| !s.1).unwrap();
        s.0 -= 1;
    }

    fn inside(&self) -> usize {
        self.0 .0.lock().unwrap().0
    }

    /// Waits until `n` hooks are inside, then long enough for any further one to have entered too.
    async fn settles_at(&self, n: usize) {
        for _ in 0..1000 {
            if self.inside() >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(SETTLE).await;
        assert_eq!(self.inside(), n, "hooks running at once");
    }

    fn open(&self) {
        self.0 .0.lock().unwrap().1 = true;
        self.0 .1.notify_all();
    }
}

/// Opens the dam when the test ends, passed or not, so no blocking thread outlives it.
struct Opens(Dam);

impl Drop for Opens {
    fn drop(&mut self) {
        self.0.open();
    }
}

/// A checked host with these read limits, whose hook holds marked events.
fn limited(limit: Option<usize>, share: Option<usize>, wait: Duration) -> (Site, Log, Dam, Opens) {
    let (log, dam) = (Log::default(), Dam::default());
    let holds = dam.clone();
    let accept = move |s: &Seen| {
        if s.holds("kumquat") {
            holds.hold();
        }
        true
    };
    let b = check_events(HostBuilder::new(), Scope::under("club"), &log, accept);
    let site = host_tuned(
        b,
        Arc::new(MemStore::new()),
        |_| {},
        |st| {
            st.read_limiter = Arc::new(ReadLimiter::new(limit, share, wait));
        },
    );
    for path in [TOPIC, OTHER, UNCOVERED] {
        seed(&site, path, "public");
    }
    let opens = Opens(dam.clone());
    (site, log, dam, opens)
}

/// A stream read in its own task up to the first frame of the event `name`.
fn reading(mut f: Frames, name: &'static str) -> JoinHandle<Vec<String>> {
    tokio::spawn(async move { f.through(name).await })
}

async fn streams(
    site: &Site,
    uri: &str,
    who: Option<&str>,
    n: usize,
    until: &'static str,
) -> Vec<JoinHandle<Vec<String>>> {
    let mut all = Vec::new();
    for _ in 0..n {
        all.push(open_as(site, uri, who, None).await);
    }
    all.into_iter().map(|f| reading(f, until)).collect()
}

async fn status(site: &Site, uri: &str, who: Option<&str>) -> StatusCode {
    let token = who.map(crate::tests::grants_tests::token);
    stock(&site.st, "GET", uri, token.as_deref(), &[], None).await.status
}

#[tokio::test]
async fn reads_answer_while_hooks_hold_every_event_slot() {
    let (site, _log, dam, _opens) = limited(Some(4), None, WAIT);
    let waiting = streams(&site, "/act/club/room", Some("alice"), 5, "ping").await;
    publish(&site, TOPIC, "ping", MARKED);
    dam.settles_at(2).await;
    assert_eq!(status(&site, "/act", Some("alice")).await, StatusCode::OK, "a listing");
    assert_eq!(status(&site, "/.well-known/restact", Some("alice")).await, StatusCode::OK, "discovery");
    assert_eq!(dam.inside(), 2, "the hooks still hold their slots");
    drop(waiting);
}

#[tokio::test]
async fn anonymous_reads_answer_while_anonymous_hooks_hold_their_share() {
    let (site, _log, dam, _opens) = limited(Some(8), Some(4), WAIT);
    let waiting = streams(&site, "/act/club/room", None, 6, "ping").await;
    let others = streams(&site, "/act/club/other", Some("alice"), 1, "ping").await;
    publish(&site, TOPIC, "ping", MARKED);
    dam.settles_at(2).await;
    assert_eq!(status(&site, "/act", None).await, StatusCode::OK, "an anonymous listing");
    assert_eq!(status(&site, "/.well-known/restact", None).await, StatusCode::OK, "anonymous discovery");
    // An anonymous stream that waits holds none of the slots the authenticated checks use.
    publish(&site, OTHER, "ping", MARKED);
    dam.settles_at(3).await;
    drop((waiting, others));
}

#[tokio::test]
async fn a_small_limit_keeps_a_permit_for_each_side() {
    for limit in [2, 3] {
        let (site, _log, dam, _opens) = limited(Some(limit), None, WAIT);
        let waiting = streams(&site, "/act/club/room", Some("alice"), 3, "ping").await;
        publish(&site, TOPIC, "ping", MARKED);
        dam.settles_at(1).await;
        assert_eq!(status(&site, "/act", Some("alice")).await, StatusCode::OK, "a listing under a limit of {limit}");
        drop(waiting);
    }
}

#[tokio::test]
async fn a_listing_and_an_event_take_turns_on_the_only_permit() {
    let (site, _log, dam, _opens) = limited(Some(1), None, Duration::from_secs(20));
    let f = open(&site, "/act/club/room", "alice", None).await;

    // The listing first: the event's check waits for the permit.
    let held = site.st.read_limiter.acquire(false, "").await.expect("the only permit");
    publish(&site, TOPIC, "first", MARKED);
    let stream = reading(f, "second");
    dam.settles_at(0).await;
    drop(held);
    dam.settles_at(1).await;

    // The check first: the listing waits, and is answered once the hook returns.
    let st = site.st.clone();
    let listing = tokio::spawn(async move {
        let token = crate::tests::grants_tests::token("alice");
        stock(&st, "GET", "/act", Some(&token), &[], None).await.status
    });
    tokio::time::sleep(SETTLE).await;
    assert!(!listing.is_finished(), "the listing waits for the permit the check holds");
    dam.open();
    assert_eq!(listing.await.unwrap(), StatusCode::OK);
    // The same stream goes on.
    publish(&site, TOPIC, "second", PLAIN);
    stream.await.expect("the stream goes on");
}

#[tokio::test]
async fn a_stream_that_lags_behind_the_cap_is_told() {
    let (site, log, dam, _opens) = limited(Some(2), None, WAIT);
    let holder = streams(&site, "/act/club/other", Some("alice"), 1, "never").await;
    publish(&site, OTHER, "ping", MARKED);
    dam.settles_at(1).await;

    let victim = streams(&site, "/act/club/room", Some("alice"), 1, "gap").await.remove(0);
    publish(&site, TOPIC, "ping", PLAIN);
    tokio::time::sleep(SETTLE).await;
    assert_eq!(log.count(), 1, "the second stream's check waits for a slot");
    // More than the live channel holds.
    for _ in 0..300 {
        publish(&site, TOPIC, "ping", PLAIN);
    }
    dam.open();
    let frames = victim.await.expect("the lagging stream is told");
    assert!(frames.last().unwrap().contains("event: gap\n"), "{frames:?}");
    drop(holder);
}

#[tokio::test]
async fn a_replay_that_waits_for_the_cap_is_told_what_it_lost_meanwhile() {
    let (site, log, dam, _opens) = limited(Some(2), None, WAIT);
    let holder = streams(&site, "/act/club/other", Some("alice"), 1, "never").await;
    publish(&site, OTHER, "ping", MARKED);
    dam.settles_at(1).await;

    for name in ["a", "b", "c"] {
        publish(&site, TOPIC, name, PLAIN);
    }
    let victim = streams(&site, "/act/club/room", Some("alice"), 1, "gap").await.remove(0);
    tokio::time::sleep(SETTLE).await;
    assert_eq!(log.count(), 1, "the replay's check waits for a slot");
    for _ in 0..300 {
        publish(&site, TOPIC, "live", PLAIN);
    }
    dam.open();
    let frames = victim.await.expect("the lagging stream is told");
    let names: Vec<bool> =
        ["a", "b", "c", "gap"].into_iter().zip(&frames).map(|(n, f)| f.contains(&format!("event: {n}\n"))).collect();
    assert_eq!(names, [true; 4], "the replay, then the gap: {frames:?}");
    drop(holder);
}

#[tokio::test]
async fn an_unchecked_stream_is_not_slowed_by_the_cap() {
    let (site, _log, dam, _opens) = limited(Some(4), None, WAIT);
    let waiting = streams(&site, "/act/club/room", Some("alice"), 5, "ping").await;
    let mut unchecked = open(&site, "/act/open/room", "alice", None).await;
    publish(&site, TOPIC, "ping", MARKED);
    dam.settles_at(2).await;
    publish(&site, UNCOVERED, "ping", MARKED);
    unchecked.through("ping").await;
    assert_eq!(dam.inside(), 2, "the hooks still hold their slots");
    drop(waiting);
}

#[tokio::test]
async fn a_stream_that_leaves_while_it_waits_holds_no_slot() {
    let (site, log, dam, _opens) = limited(Some(2), None, WAIT);
    let mut holder = open(&site, "/act/club/other", "alice", None).await;
    publish(&site, OTHER, "held", MARKED);
    let held = tokio::spawn(async move {
        holder.through("after").await;
    });
    dam.settles_at(1).await;
    let gone = streams(&site, "/act/club/room", Some("alice"), 1, "ping").await.remove(0);
    publish(&site, TOPIC, "ping", PLAIN);
    tokio::time::sleep(SETTLE).await;
    gone.abort();
    assert!(gone.await.is_err(), "the waiting stream left");
    dam.open();
    publish(&site, OTHER, "after", PLAIN);
    held.await.unwrap();
    assert_eq!(log.count(), 2, "the stream that left was never judged");
    let mut next = open(&site, "/act/club/room", "alice", Some(0)).await;
    next.through("ping").await;
}

#[tokio::test]
async fn with_no_read_limit_every_check_runs_at_once() {
    let (site, _log, dam, _opens) = limited(None, None, WAIT);
    let waiting = streams(&site, "/act/club/room", Some("alice"), 5, "ping").await;
    publish(&site, TOPIC, "ping", MARKED);
    dam.settles_at(5).await;
    drop(waiting);
}

#[tokio::test]
async fn an_anonymous_share_of_one_holds_one_check_and_no_one_elses_reads() {
    let (site, _log, dam, _opens) = limited(Some(4), Some(1), WAIT);
    let waiting = streams(&site, "/act/club/room", None, 3, "ping").await;
    publish(&site, TOPIC, "ping", MARKED);
    dam.settles_at(1).await;
    assert_eq!(status(&site, "/act", None).await, StatusCode::TOO_MANY_REQUESTS, "the check holds the whole share");
    assert_eq!(status(&site, "/act", Some("alice")).await, StatusCode::OK, "a signed-in listing");
    drop(waiting);
}

#[tokio::test]
async fn anonymous_checks_keep_to_half_the_limit_with_no_share() {
    let (site, _log, dam, _opens) = limited(Some(4), None, WAIT);
    let waiting = streams(&site, "/act/club/room", None, 4, "ping").await;
    publish(&site, TOPIC, "ping", MARKED);
    dam.settles_at(2).await;
    assert_eq!(status(&site, "/act", None).await, StatusCode::OK, "an anonymous listing");
    drop(waiting);
}

#[tokio::test]
async fn a_client_that_leaves_during_its_hook_leaves_the_slot_with_the_hook() {
    let (site, log, dam, _opens) = limited(Some(2), None, WAIT);
    let gone = streams(&site, "/act/club/room", Some("alice"), 1, "ping").await.remove(0);
    publish(&site, TOPIC, "ping", MARKED);
    dam.settles_at(1).await;
    gone.abort();
    assert!(gone.await.is_err(), "the client left");

    let next = streams(&site, "/act/club/other", Some("alice"), 1, "ping").await.remove(0);
    publish(&site, OTHER, "ping", PLAIN);
    tokio::time::sleep(SETTLE).await;
    assert_eq!((dam.inside(), log.count()), (1, 1), "the running hook still holds the only slot");
    dam.open();
    next.await.expect("the slot is free once the hook returns");
}
