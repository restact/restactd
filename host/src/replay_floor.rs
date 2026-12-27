//! The authorization floor of event replay (ADR-0158): a mark recorded with every change to the
//! authority that governs reads of an object, and the one function that turns a cursor and the
//! floors into where a replay starts.
//!
//! A mark is the reserved attribute [`ATTR`], `"<epoch>:<seq>"`, written by the same `put_attrs` as
//! the `$policy`, `$owner` or `prop:`-matcher property change it records, so it is atomic with it on every store. Like every
//! `$` name it never reaches a representation, a listing or `shape`, and a client or verb write that
//! names it is refused.

use crate::events::{EventBus, Retained};
use crate::store::{Attrs, Store};

/// The reserved attribute that holds the mark.
pub(crate) const ATTR: &str = "$replay-floor";

/// A reader of a cluster's `(epoch, high-water)`; `None` when it cannot be read.
pub type SequenceMark = dyn Fn() -> Option<(String, u64)> + Send + Sync;

/// The text of a mark.
pub(crate) fn format_mark(epoch: &str, seq: u64) -> String {
    format!("{epoch}:{seq}")
}

/// Record `mark` into `attrs`, the map about to be written back.
pub(crate) fn stamp(attrs: &mut Attrs, mark: &(String, u64)) {
    attrs.insert(ATTR.to_string(), format_mark(&mark.0, mark.1).into());
}

/// The seq `attrs`' mark withholds up to. A mark of `epoch` withholds up to its own seq; a mark of another
/// epoch cannot be placed among this bus's seqs, so it withholds everything that predates the boot, `boot_seq`
/// (ADR-0158 D2). A mark that cannot be read withholds every retained event, since the record is corrupt and
/// the host cannot say what it covered.
pub(crate) fn mark_seq(attrs: &Attrs, epoch: &str, boot_seq: u64) -> u64 {
    let Some(v) = attrs.get(ATTR) else { return 0 };
    // A worker's `pending` is above everything of its own epoch. Of another epoch the parent that never
    // replaced it has gone, and its run's events were never republished, so the boot's history bounds it.
    if let Some(e) = v.as_str().and_then(|s| s.strip_prefix(PENDING_PREFIX)) {
        return if e == epoch { u64::MAX } else { boot_seq };
    }
    let Some((e, seq)) = v.as_str().and_then(|s| s.rsplit_once(':')) else { return u64::MAX };
    let Ok(seq) = seq.parse::<u64>() else { return u64::MAX };
    if e == epoch {
        seq
    } else {
        boot_seq
    }
}

/// What a late delivery may do with a topic's events (ADR-0156 D8, ADR-0158 D7/D8).
pub(crate) enum LateVerdict {
    Deliver,
    /// Deleted since the run began: dropped with no gap.
    Deleted,
    /// Held back by the authorization floor: dropped, and the topic's readers are told.
    Withheld,
}

/// The authorization-floor term of a delivery decided after the publish: whether a floor read for a topic
/// withholds an event dated `dated`. An unreadable floor withholds; no governing mark never does.
pub(crate) fn withheld_by_floor(floor: Result<Option<u64>, ()>, dated: u64) -> bool {
    match floor {
        Err(()) => true,
        Ok(None) => false,
        Ok(Some(f)) => f >= dated,
    }
}

/// The stored value of every property the object's own `$policy.read` names with a `prop:` matcher, taken
/// before a write. A matcher resolves against the object's own members only, so these values are all that
/// can change who may read it through a property (ADR-0158 D11). A `write` or `delete` matcher decides who
/// may write, not who may read, and is not named here.
pub(crate) struct ReadProps(Vec<(String, Option<serde_json::Value>)>);

impl ReadProps {
    pub(crate) fn of(attrs: &Attrs) -> Self {
        let Some(raw) = attrs.get("$policy").and_then(|v| v.as_str()) else { return Self(Vec::new()) };
        let Ok(rec) = serde_json::from_str::<crate::store::ObjectPolicyRecord>(raw) else { return Self(Vec::new()) };
        let mut names: Vec<String> = rec
            .read
            .iter()
            .filter_map(|t| match crate::policy::Subject::parse(t) {
                crate::policy::Subject::Prop(n) => Some(n),
                _ => None,
            })
            .collect();
        names.sort();
        names.dedup();
        Self(
            names
                .into_iter()
                .map(|n| {
                    let v = attrs.get(&n).cloned();
                    (n, v)
                })
                .collect(),
        )
    }

    /// Whether the committed map holds a different value (or none, or a new one) for any of them.
    pub(crate) fn changed_in(&self, after: &Attrs) -> bool {
        self.0.iter().any(|(n, v)| after.get(n) != v.as_ref())
    }
}

/// Whether a stored `$policy` going from `before` to `after` can change who reads anything. One that differs only in
/// who may list, or hands only that down, cannot (ADR-0228).
pub(crate) fn policy_moves(before: Option<&serde_json::Value>, after: Option<&serde_json::Value>) -> bool {
    before != after
        && match (before.and_then(without_list), after.and_then(without_list)) {
            (Some(before), Some(after)) => before != after,
            _ => true,
        }
}

fn without_list(policy: &serde_json::Value) -> Option<String> {
    use crate::store::Inherit;
    let mut record = crate::store::parse_object_policy(policy.as_str()?)?;
    record.list = None;
    record.inherit = match record.inherit {
        Inherit::List => Inherit::Off,
        Inherit::ReadAndList => Inherit::Read,
        other => other,
    };
    serde_json::to_string(&record).ok()
}

/// What a worker's commit stores for a change the parent must date: above every retained event, since it
/// does not parse as a mark (ADR-0158 D11).
pub(crate) const PENDING: &str = "pending";

/// `pending` qualified by the parent's epoch: `pending:<epoch>`.
pub(crate) const PENDING_PREFIX: &str = "pending:";

/// The epoch and seq of a mark; `None` for one that is pending or cannot be read.
fn readable(v: &serde_json::Value) -> Option<(&str, u64)> {
    let (epoch, seq) = v.as_str().filter(|v| !is_pending(v))?.rsplit_once(':')?;
    Some((epoch, seq.parse().ok()?))
}

/// The mark a deletion that changes nobody's authority leaves (ADR-0158 D4): the object's, or whichever of it and
/// the standing tombstone's withholds more. `None`, for a mark of the moment, where one is pending or cannot be
/// read, or where their epochs differ: which of those withholds more changes with the boot.
pub(crate) fn left_by_delete<'a>(
    own: &'a serde_json::Value,
    held: Option<&'a serde_json::Value>,
) -> Option<&'a serde_json::Value> {
    let (epoch, seq) = readable(own)?;
    let Some(held) = held else { return Some(own) };
    let (held_epoch, held_seq) = readable(held)?;
    (held_epoch == epoch).then_some(if held_seq > seq { held } else { own })
}

/// Whether `v` is a worker's `pending` mark, qualified or not.
pub(crate) fn is_pending(v: &str) -> bool {
    v == PENDING || v.starts_with(PENDING_PREFIX)
}

/// Where a replay starts: after the cursor and after every floor term (ADR-0158 D8). The authorization
/// floor is one term; the deletion floor of ADR-0156 adds its own here, so both bound one replay.
pub(crate) fn replay_start(cursor: u64, floors: &[u64]) -> u64 {
    floors.iter().copied().fold(cursor, u64::max)
}

/// The store key prefix of a tombstone (ADR-0158 D4): `@replay-floor/<path>`, outside every client path.
pub(crate) const TOMBSTONE_PREFIX: &str = "@replay-floor/";

/// The store key of `path`'s tombstone.
pub(crate) fn tombstone_key(path: &str) -> String {
    format!("{TOMBSTONE_PREFIX}{path}")
}

/// Run `body` holding the lock of the anchor path a tombstone belongs to, so a sweep cannot remove a
/// tombstone a concurrent delete of that path has just written.
pub type TombstoneLock<'a> = dyn Fn(&str, &mut dyn FnMut() -> std::io::Result<()>) -> std::io::Result<()> + 'a;

/// Whether a tombstone can no longer withhold anything (ADR-0158 D4): no retained event at or under its path is
/// one it withholds, anywhere a current or later boot serves from. A mark that cannot be read withholds
/// everything and stays, and so does one the retained events cannot be checked against.
fn removable(attrs: &Attrs, path: &str, r: &Retained) -> bool {
    let Some((e, seq)) = attrs.get(ATTR).and_then(|v| v.as_str()).and_then(|s| s.rsplit_once(':')) else {
        return false;
    };
    let Ok(seq) = seq.parse::<u64>() else { return false };
    r.withholds(path, e, seq) == Some(false)
}

/// Tombstones read per page of the sweep's prefix query.
const SWEEP_PAGE: usize = 200;

/// Remove the tombstones (`@replay-floor/<path>`) that can no longer withhold anything (see [`removable`]).
/// `gather` reads the retained events and runs after each page is read, so every tombstone judged was written
/// before the set it is judged against; a tombstone written while the sweep pages is never judged by an older
/// set. `lock` serializes each removal with a delete of the same path. Returns how many it removed.
pub(crate) fn sweep_tombstones_locked(
    store: &dyn Store,
    gather: &dyn Fn() -> std::io::Result<Retained>,
    lock: &TombstoneLock<'_>,
) -> std::io::Result<usize> {
    let mut removed = 0;
    let mut cursor = None;
    loop {
        let q = crate::store::Query {
            prefix: TOMBSTONE_PREFIX.to_string(),
            limit: SWEEP_PAGE,
            cursor: cursor.take(),
            ..Default::default()
        };
        let (rows, next) = store.query(&q)?;
        let r = &gather()?;
        for row in rows {
            let Some(path) = row.path.strip_prefix(TOMBSTONE_PREFIX) else { continue };
            if !removable(&row.attrs, path, r) {
                continue;
            }
            lock(path, &mut || {
                // Re-read under the lock: a delete of the path may have rewritten the tombstone with a newer mark
                // and an event the gathered set predates, so only the mark that was judged is removed.
                let now = store.get_attrs(&row.path)?;
                if now.get(ATTR) == row.attrs.get(ATTR) && removable(&now, path, r) {
                    store.delete_attrs(&row.path)?;
                    removed += 1;
                }
                Ok(())
            })?;
        }
        match next {
            Some(c) => cursor = Some(c),
            None => return Ok(removed),
        }
    }
}

/// Sweep once against `bus`. Nothing to do for a bus with no readable retention (a worker's, or a transport
/// that cannot say). The durable log record is read too, since a later durable boot serves it whatever this
/// boot keeps; a record that cannot be read keeps every tombstone. The retained events are gathered once per
/// page of tombstones, and only when one exists.
pub(crate) fn sweep_once(store: &dyn Store, bus: &EventBus, coordinator: &dyn crate::coordinator::Coordinator) {
    let probe = crate::store::Query { prefix: TOMBSTONE_PREFIX.to_string(), limit: 1, ..Default::default() };
    match store.query(&probe) {
        Ok((rows, _)) if rows.is_empty() => return,
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(target: crate::telemetry::facade::TARGET_BOOT, "warning: cannot sweep replay-floor tombstones: {e}");
            return;
        }
    }
    if bus.retained().is_none() {
        return;
    }
    let gather = || {
        let mut r = bus.retained().ok_or_else(|| std::io::Error::other("the bus keeps no readable retention"))?;
        if let Some(log) = crate::events::stored_log(store)? {
            r.add_source(log);
        }
        Ok(r)
    };
    let lock = |path: &str, body: &mut dyn FnMut() -> std::io::Result<()>| {
        coordinator
            .with_locks(&[path], &mut || body().map_err(|e| crate::wasm_exec::InvokeError::Trap(e.to_string())))
            .map_err(|e| std::io::Error::other(e.to_string()))
    };
    if let Err(e) = sweep_tombstones_locked(store, &gather, &lock) {
        tracing::warn!(target: crate::telemetry::facade::TARGET_BOOT, "warning: cannot sweep replay-floor tombstones: {e}");
    }
}

/// Sweep at boot, then hourly, for the life of the server (ADR-0158 D4).
pub(crate) fn spawn_sweeper(
    store: std::sync::Arc<dyn Store>,
    bus: std::sync::Arc<EventBus>,
    coordinator: std::sync::Arc<dyn crate::coordinator::Coordinator>,
) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            tick.tick().await;
            let (s, b, c) = (store.clone(), bus.clone(), coordinator.clone());
            let _ = tokio::task::spawn_blocking(move || sweep_once(&*s, &b, &*c)).await;
        }
    });
}

/// Where a mark is taken from (ADR-0158 D3). The server records from its bus, inside the write's critical
/// section; the offline command, which has no bus, derives the same pair from what is stored.
pub(crate) enum MarkSource<'a> {
    /// No mark is recorded.
    #[cfg(test)]
    None,
    /// The running server's bus.
    Bus(&'a EventBus),
    /// The cluster's sequence high-water, for the PostgreSQL command (one more node, ADR-0131).
    Sequence(&'a SequenceMark),
    /// The durable log on a filesystem store.
    Durable(&'a dyn Store),
}

impl MarkSource<'_> {
    /// The mark to record now. `Err` when the source exists but cannot say, so the write stops rather than
    /// commit a change without its mark.
    pub(crate) fn current(&self) -> Result<Option<(String, u64)>, String> {
        let unreadable = || "the event sequence high-water could not be read".to_string();
        match self {
            #[cfg(test)]
            MarkSource::None => Ok(None),
            MarkSource::Bus(b) => match b.replay_mark() {
                Some(m) => Ok(Some(m)),
                None if b.is_capturing() => Ok(None),
                None => Err(unreadable()),
            },
            MarkSource::Sequence(f) => f().map(Some).ok_or_else(unreadable),
            MarkSource::Durable(s) => crate::events::durable_mark(*s),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(mark: Option<&str>) -> Attrs {
        let mut a = Attrs::new();
        if let Some(m) = mark {
            a.insert(ATTR.to_string(), m.into());
        }
        a
    }

    #[test]
    fn a_mark_counts_in_its_own_epoch_only() {
        assert_eq!(mark_seq(&attrs(Some("e1:7")), "e1", 3), 7);
        assert_eq!(mark_seq(&attrs(None), "e1", 3), 0);
    }

    #[test]
    fn a_mark_of_another_epoch_withholds_what_predates_the_boot() {
        assert_eq!(mark_seq(&attrs(Some("e1:7")), "e2", 5), 5);
        assert_eq!(mark_seq(&attrs(Some("e1:7")), "e2", 0), 0);
    }

    #[test]
    fn the_epoch_is_split_at_the_last_colon() {
        assert_eq!(mark_seq(&attrs(Some("a:b:9")), "a:b", 0), 9);
    }

    #[test]
    fn a_pending_mark_withholds_all_of_its_own_epoch_and_the_boot_history_of_another() {
        assert_eq!(mark_seq(&attrs(Some("pending:e1")), "e1", 3), u64::MAX);
        assert_eq!(
            mark_seq(&attrs(Some("pending:e1")), "e2", 5),
            5,
            "a parent that died before replacing it leaves one boot's cost"
        );
        assert_eq!(
            mark_seq(&attrs(Some("pending:a:b")), "a:b", 3),
            u64::MAX,
            "the epoch is everything after the prefix"
        );
        assert_eq!(mark_seq(&attrs(Some("pending")), "e1", 3), u64::MAX, "an unqualified one withholds everything");
        assert!(is_pending("pending") && is_pending("pending:e") && !is_pending("e:3"));
    }

    #[test]
    fn a_corrupt_mark_withholds_everything() {
        assert_eq!(mark_seq(&attrs(Some("nocolon")), "e", 0), u64::MAX);
        assert_eq!(mark_seq(&attrs(Some("e:x")), "e", 0), u64::MAX);
        let mut a = Attrs::new();
        a.insert(ATTR.to_string(), serde_json::json!(5));
        assert_eq!(mark_seq(&a, "e", 0), u64::MAX);
    }

    #[test]
    fn a_delete_carries_only_readable_marks_of_one_epoch() {
        let v = |s: &str| serde_json::Value::from(s);
        let left = |own: &str, held: Option<&str>| {
            left_by_delete(&v(own), held.map(v).as_ref()).map(|m| m.as_str().expect("text").to_string())
        };
        assert_eq!(left("a:b:9", None).as_deref(), Some("a:b:9"));
        assert_eq!(left("e1:2", Some("e1:7")).as_deref(), Some("e1:7"));
        assert_eq!(left("e1:7", Some("e1:2")).as_deref(), Some("e1:7"));
        for bad in ["e1:x", "e1", "pending", "pending:e1", "pending:7"] {
            assert_eq!(left(bad, None), None, "{bad}");
            assert_eq!(left("e1:7", Some(bad)), None, "{bad}");
        }
        assert_eq!(left("e1:7", Some("e2:7")), None);
        assert_eq!(left_by_delete(&serde_json::json!(5), None), None);
    }

    #[test]
    fn a_change_of_who_may_list_moves_no_floor() {
        let v = |s: &str| serde_json::Value::from(s);
        let moves = |b: &str, a: &str| policy_moves(Some(&v(b)), Some(&v(a)));
        let plain = r#"{"read":["sub:a"]}"#;
        for same in [
            r#"{"read":["sub:a"],"list":["public"]}"#,
            r#"{"read":["sub:a"],"inherit":["list"]}"#,
            r#"{"read":["sub:a"],"list":["owner"],"inherit":["list"]}"#,
        ] {
            assert!(!moves(plain, same) && !moves(same, plain), "{same}");
        }
        assert!(!moves(r#"{"read":["sub:a"],"inherit":["read"]}"#, r#"{"read":["sub:a"],"inherit":["read","list"]}"#));
        for other in [
            r#"{"read":["sub:b"],"list":["public"]}"#,
            r#"{"read":["sub:a"],"inherit":["read","list"]}"#,
            r#"{"read":["sub:a"],"inherit":true}"#,
            "not a policy",
        ] {
            assert!(moves(plain, other) && moves(other, plain), "{other}");
        }
        assert!(policy_moves(None, Some(&v(plain))) && policy_moves(Some(&v(plain)), None));
        assert!(!policy_moves(None, None));
    }

    #[test]
    fn a_replay_starts_after_the_highest_term() {
        assert_eq!(replay_start(4, &[]), 4);
        assert_eq!(replay_start(4, &[2]), 4);
        assert_eq!(replay_start(4, &[9, 6]), 9);
    }
}
