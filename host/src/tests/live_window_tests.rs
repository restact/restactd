//! The bus-wide live window (ADR-0169): the events held for live subscribers are one shared copy per
//! publish, bounded in bytes, and a receiver whose event the window let go gets one coalesced `Lagged`.
//!
//! The window size W is the larger of the bus's two budgets. Assertions are written against the window's
//! own measure where they can be, and otherwise as bounds that hold for any measure within a few hundred
//! bytes of an event's data, so they do not pin the allowance for the allocation.
use crate::events::{live_measure, Event, EventBus};
use std::time::Duration;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

const KIB: usize = 1024;
const W: usize = 256 * KIB;
const EVENT_DATA: usize = 16 * KIB;

fn bus() -> EventBus {
    EventBus::with_budgets(64 * KIB, W)
}

fn data() -> String {
    "x".repeat(EVENT_DATA)
}

/// More than W of events on `topic`, none of which any receiver under test listens to.
fn flood(bus: &EventBus, topic: &str) {
    let d = data();
    for _ in 0..32 {
        bus.publish(topic, "flood", &d);
    }
}

/// A `try_recv` outcome as text, so a failed comparison names what arrived.
fn shown(r: Result<Event, TryRecvError>) -> String {
    match r {
        Ok(ev) => format!("Event(seq {})", ev.seq),
        Err(e) => format!("{e:?}"),
    }
}

#[derive(Debug, PartialEq)]
enum Got {
    Lag(u64),
    Ev(u64),
}

/// Everything `rx` yields without waiting, in order.
fn drain(mut next: impl FnMut() -> Result<Event, TryRecvError>) -> Vec<Got> {
    let mut out = Vec::new();
    loop {
        match next() {
            Ok(ev) => out.push(Got::Ev(ev.seq)),
            Err(TryRecvError::Lagged(n)) => out.push(Got::Lag(n)),
            Err(TryRecvError::Empty | TryRecvError::Closed) => return out,
        }
    }
}

/// `drain`'s shape for a receiver that fell behind: one lag first, then a contiguous tail ending at
/// `last`. Returns the lag and the tail's length.
fn lag_then_tail(got: &[Got], published: usize, last: u64) -> (u64, usize) {
    let Some(Got::Lag(n)) = got.first() else { panic!("the first thing a lagging reader gets is a Lagged: {got:?}") };
    let tail: Vec<u64> = got[1..]
        .iter()
        .map(|g| match g {
            Got::Ev(s) => *s,
            Got::Lag(_) => panic!("exactly one Lagged, coalesced: {got:?}"),
        })
        .collect();
    assert!(*n > 0, "events were evicted, so the lag is not zero");
    assert_eq!(*n as usize + tail.len(), published, "the lag counts exactly the events the window let go: {got:?}");
    assert!(tail.windows(2).all(|w| w[1] == w[0] + 1), "the tail is contiguous and in order: {tail:?}");
    assert_eq!(tail.last().copied(), Some(last), "the tail ends at the newest event");
    // The window holds about W / 16.5 KiB events; the exact count depends only on the allocation allowance.
    assert!((14..=16).contains(&tail.len()), "the window kept {} events of {EVENT_DATA} data bytes in W = {W}", tail.len());
    (*n, tail.len())
}

/// U9. One shared copy per publish, and the window never holds more than W plus the event that tipped it.
/// Kills: no window; a copy per channel (the four receivers would multiply the growth by four); an
/// unbounded window.
#[tokio::test]
async fn u9_the_window_is_bounded_and_holds_one_copy_per_publish() {
    let bus = bus();
    let _rxs = (
        bus.subscribe("a/b/c/d", 0).1,
        bus.subscribe_subtree("a"),
        bus.subscribe_subtree("a/b"),
        bus.subscribe_subtree("a/b/c"),
    );
    let d = data();
    let mut exact_steps = 0;
    for _ in 0..64 {
        let before = bus.live_bytes();
        let ev = bus.publish("a/b/c/d", "say", &d);
        let (after, m) = (bus.live_bytes(), live_measure(&ev));
        assert!(after <= W + m, "the window holds {after} bytes; W = {W}, one event = {m}");
        if before + m <= W {
            assert_eq!(after - before, m, "a publish adds one event's measure, not one per channel");
            exact_steps += 1;
        }
    }
    assert!(exact_steps >= 10, "control: the growth check ran before eviction began ({exact_steps} steps)");
}

/// U10. Four receivers on one publish run, none reading: each is told once how many it lost, then gets
/// exactly what the window still holds.
/// Kills: a silent drop; no window (all 64 arrive, 64 being fewer than 256 slots); a per-receiver count that
/// differs from what the window evicted.
#[tokio::test]
async fn u10_a_lagging_reader_gets_a_gap_never_a_silent_drop() {
    let bus = bus();
    let mut rxs = [
        bus.subscribe("a/b/c/d", 0).1,
        bus.subscribe_subtree("a"),
        bus.subscribe_subtree("a/b"),
        bus.subscribe_subtree("a/b/c"),
    ];
    let d = data();
    let mut last = 0;
    for _ in 0..64 {
        last = bus.publish("a/b/c/d", "say", &d).seq;
    }
    let mut lags = Vec::new();
    for (i, rx) in rxs.iter_mut().enumerate() {
        let got = drain(|| rx.try_recv());
        let (n, _) = lag_then_tail(&got, 64, last);
        lags.push(n);
        assert!(got.len() > 1, "receiver {i} still gets the events the window holds");
    }
    assert!(lags.windows(2).all(|w| w[0] == w[1]), "every receiver lost the same events: {lags:?}");
}

/// U10b. A quiet channel's receiver is told at once that its only event expired, never at the channel's next
/// publish; and a look-ahead that expires before it is returned is counted, not returned.
/// Kills: a receiver that awaits while it owes a count (the blocking half times out); a look-ahead held as
/// the event itself (the last step returns an event the window let go).
#[tokio::test]
async fn u10b_an_expired_tail_on_a_quiet_channel_and_a_look_ahead_that_expires() {
    let bus = bus();
    let mut first = bus.subscribe("a", 0).1;
    let mut second = bus.subscribe("a", 0).1;
    bus.publish("a", "say", "{}");
    flood(&bus, "b");

    assert_eq!(shown(first.try_recv()), "Lagged(1)", "the expired event is a lag, not an event");
    assert_eq!(shown(first.try_recv()), "Empty");
    let blocked = tokio::time::timeout(Duration::from_secs(1), second.recv()).await;
    let blocked = blocked.expect("recv must report the owed lag without waiting for a publish");
    assert_eq!(blocked.map(|e| e.seq), Err(RecvError::Lagged(1)));

    let mut third = bus.subscribe("c", 0).1;
    bus.publish("c", "say", "{}");
    flood(&bus, "b");
    let kept = bus.publish("c", "say", "{}").seq;
    assert_eq!(shown(third.try_recv()), "Lagged(1)", "the first c event expired; the second is held as the look-ahead");
    flood(&bus, "b");
    assert_eq!(shown(third.try_recv()), "Lagged(1)", "the look-ahead expired before it was returned (seq {kept})");
    assert_eq!(shown(third.try_recv()), "Empty");
}

/// U11. A reader that keeps up never sees a lag, whatever a reader that does not is told.
/// Kills: a lag that is global instead of per reader; no window (B gets every event).
#[tokio::test]
async fn u11_readers_are_independent() {
    let bus = bus();
    let mut a = bus.subscribe("t", 0).1;
    let mut b = bus.subscribe("t", 0).1;
    let d = data();
    let mut last = 0;
    for i in 0..60 {
        let ev = bus.publish("t", "say", &d);
        last = ev.seq;
        match a.try_recv() {
            Ok(got) => assert_eq!(got.seq, ev.seq, "A sees publish {i} right after it"),
            other => panic!("A kept up, so publish {i} reaches it: {other:?}"),
        }
    }
    assert_eq!(shown(a.try_recv()), "Empty", "A saw every event and no lag");
    lag_then_tail(&drain(|| b.try_recv()), 60, last);
}

/// U12a. The topic gap signal is a window entry like any event, and reaches a reader that has not fallen
/// behind with its `late` cell intact.
/// Kills: a signal that bypasses the window (live_bytes does not move); a signal that loses its cell.
#[tokio::test]
async fn u12_a_topic_gap_signal_goes_through_the_window_with_its_cell() {
    let bus = bus();
    let mut rx = bus.subscribe("g", 0).1;
    let before = bus.live_bytes();
    bus.signal_topic_gap("g");
    assert!(bus.live_bytes() > before, "the signal is held in the window");
    let ev = rx.recv().await.expect("the signal reaches a reader that has not fallen behind");
    assert_eq!((ev.name.as_str(), ev.seq), ("gap", 0));
    let cell = ev.late.expect("the floor-gap marker survives");
    assert!(cell.get().is_none(), "the cell is still empty: it marks a floor gap");
}

/// U12b. An `onDelete`'s read set rides the window to a subtree reader, and the window charges sixteen times
/// its encoded length for it.
/// Kills: a window that drops the set (the gates need it); a measure that ignores it.
#[tokio::test]
async fn u12_a_delete_keeps_its_read_set_and_the_window_charges_for_it() {
    use crate::policy::{PreDeleteRead, ReadAtom::Sub};
    let bus = bus();
    let mut rx = bus.subscribe_subtree("ws/w1");
    let set = std::sync::Arc::new(PreDeleteRead::from_atoms((0..100).map(|i| Sub(format!("subject-{i:05}"))).collect()));

    let b0 = bus.live_bytes();
    let plain = bus.publish("ws/w1/e", "onDelete", "{}");
    let b1 = bus.live_bytes();
    let del = bus.publish_delete("ws/w1/d", "onDelete", "{}", set.clone());
    let b2 = bus.live_bytes();

    let (plain_growth, del_growth) = (b1 - b0, b2 - b1);
    assert_eq!(plain_growth, live_measure(&plain));
    assert_eq!(del_growth, live_measure(&del), "the window grows by the event's measure");
    assert!(
        del_growth >= plain_growth + 16 * set.encode().len(),
        "the read set is charged sixteen times its encoding: plain {plain_growth}, with set {del_growth}"
    );

    assert!(rx.recv().await.expect("plain").pre_delete_read.is_none());
    let got = rx.recv().await.expect("the delete reaches the subtree reader");
    assert_eq!(got.pre_delete_read.expect("the set rides the window").encode(), set.encode());
}

/// U12c. Once the window lets a signal or a delete go, it is counted in the reader's one lag like any event.
/// Kills: a signal that vanishes from the count; a lag per kind of entry.
#[tokio::test]
async fn u12_an_evicted_signal_and_an_evicted_delete_are_counted_in_one_lag() {
    use crate::policy::{PreDeleteRead, ReadAtom::Sub};
    let bus = bus();
    let mut exact = bus.subscribe("g", 0).1;
    let mut subtree = bus.subscribe_subtree("ws/w2");
    bus.signal_topic_gap("g");
    bus.publish("g", "say", "{}");
    bus.publish_delete("ws/w2/d", "onDelete", "{}", std::sync::Arc::new(PreDeleteRead::from_atoms(vec![Sub("alice".into())])));
    flood(&bus, "z");

    assert_eq!(drain(|| exact.try_recv()), vec![Got::Lag(2)], "the signal and the event are one lag of two");
    assert_eq!(drain(|| subtree.try_recv()), vec![Got::Lag(1)], "the delete is one lag of one");
}

/// U10c. tokio's own overwrite count and the expired references coalesce into one lag.
/// Kills: a receiver that returns tokio's count as its own `Lagged` and the expired run as a second one, or
/// drops its owed count when tokio reports one.
#[tokio::test]
async fn u10c_tokios_lag_and_expired_references_are_one_lag() {
    let bus = bus();
    let mut rx = bus.subscribe("a", 0).1;
    let small = "x".repeat(KIB);
    let mut last = 0;
    for _ in 0..300 {
        last = bus.publish("a", "say", &small).seq;
    }
    let got = drain(|| rx.try_recv());
    let Some(Got::Lag(n)) = got.first() else { panic!("the first thing a lagging reader gets is a Lagged: {got:?}") };
    let tail: Vec<u64> = got[1..]
        .iter()
        .map(|g| match g {
            Got::Ev(s) => *s,
            Got::Lag(_) => panic!("exactly one Lagged, coalesced: {got:?}"),
        })
        .collect();
    assert!(*n > 44, "the lag includes tokio's 44 overwritten slots and the expired references: {n}");
    assert_eq!(*n as usize + tail.len(), 300);
    assert!(tail.windows(2).all(|w| w[1] == w[0] + 1) && tail.last().copied() == Some(last), "{tail:?}");
}

/// U10d. The same scenario through `recv()`, the path every SSE stream takes.
/// Kills: a `recv` that returns tokio's own count as a `Lagged` of its own instead of owing it.
#[tokio::test]
async fn u10d_recv_coalesces_tokios_lag_and_expired_references_into_one_lag() {
    let bus = bus();
    let mut rx = bus.subscribe("a", 0).1;
    let small = "x".repeat(KIB);
    let mut last = 0;
    for _ in 0..300 {
        last = bus.publish("a", "say", &small).seq;
    }
    let first = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("no wait");
    let Err(RecvError::Lagged(n)) = first else { panic!("a lagging reader's first item is a Lagged: {first:?}") };
    let mut tail = Vec::new();
    while let Ok(item) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
        match item {
            Ok(ev) => tail.push(ev.seq),
            Err(e) => panic!("exactly one Lagged, coalesced: {e:?}"),
        }
    }
    assert!(n > 44, "the lag includes tokio's 44 overwritten slots and the expired references: {n}");
    assert_eq!(n as usize + tail.len(), 300);
    assert!(tail.windows(2).all(|w| w[1] == w[0] + 1) && tail.last().copied() == Some(last), "{tail:?}");
}
