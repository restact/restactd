//! The authorization floor of event replay (ADR-0158): a mark recorded with every change to the
//! authority that governs reads of an object, and the one function that turns a cursor and the
//! floors into where a replay starts.
//!
//! A mark is the reserved attribute [`ATTR`], `"<epoch>:<seq>"`, written by the same `put_attrs` as
//! the `$policy` or `$owner` change it records, so it is atomic with it on every store. Like every
//! `$` name it never reaches a representation, a listing or `shape`, and a client or verb write that
//! names it is refused.

use crate::events::EventBus;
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
    let Some((e, seq)) = v.as_str().and_then(|s| s.rsplit_once(':')) else { return u64::MAX };
    let Ok(seq) = seq.parse::<u64>() else { return u64::MAX };
    if e == epoch { seq } else { boot_seq }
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

/// What the sweep knows about the bus it runs against (ADR-0158 D4).
pub(crate) struct Retention<'a> {
    /// The bus's own epoch.
    pub epoch: &'a str,
    /// The highest seq no longer retained anywhere.
    pub trimmed_to: u64,
    /// Every event from before the boot is at or below this seq.
    pub boot_seq: u64,
    /// The epoch recorded in the durable log, which a later durable boot resumes; `None` when none is
    /// recorded. A log that could not be read is not a `Retention`: the caller keeps every foreign tombstone.
    pub resumable: Option<&'a str>,
}

/// Whether a tombstone can no longer withhold anything. A mark of this epoch withholds up to its seq, so it
/// goes once that is at or below `trimmed_to`. A mark of another epoch withholds up to the boot high-water,
/// so it goes only once everything at or below `boot_seq` is trimmed, and only if its epoch can never come
/// back: the epoch in the durable log is resumed by a later durable boot, even after a boot that kept no log.
/// A mark that cannot be read withholds everything and stays.
fn removable(attrs: &Attrs, r: &Retention<'_>) -> bool {
    let Some((e, seq)) = attrs.get(ATTR).and_then(|v| v.as_str()).and_then(|s| s.rsplit_once(':')) else { return false };
    let Ok(seq) = seq.parse::<u64>() else { return false };
    if e == r.epoch {
        seq <= r.trimmed_to
    } else {
        r.trimmed_to >= r.boot_seq && r.resumable != Some(e)
    }
}

/// Tombstones read per page of the sweep's prefix query.
const SWEEP_PAGE: usize = 200;

/// Remove the tombstones (`@replay-floor/<path>`) that can no longer withhold anything (see [`removable`]).
/// `lock` serializes each removal with a delete of the same path. Returns how many it removed.
pub(crate) fn sweep_tombstones_locked(store: &dyn Store, r: &Retention<'_>, lock: &TombstoneLock<'_>) -> std::io::Result<usize> {
    let mut removed = 0;
    let mut cursor = None;
    loop {
        let q = crate::store::Query { prefix: TOMBSTONE_PREFIX.to_string(), limit: SWEEP_PAGE, cursor: cursor.take(), ..Default::default() };
        let (rows, next) = store.query(&q)?;
        for row in rows {
            let Some(path) = row.path.strip_prefix(TOMBSTONE_PREFIX) else { continue };
            if !removable(&row.attrs, r) {
                continue;
            }
            lock(path, &mut || {
                // Re-read under the lock: a delete of the path may have rewritten the tombstone.
                if removable(&store.get_attrs(&row.path)?, r) {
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
/// that cannot say). A durable log that cannot be read keeps every foreign tombstone: its epoch may be the
/// one a later boot resumes.
pub(crate) fn sweep_once(store: &dyn Store, bus: &EventBus, coordinator: &dyn crate::coordinator::Coordinator) {
    let Some((epoch, trimmed_to, boot_seq)) = bus.retention() else { return };
    let resumable = match crate::events::logged_epoch(store) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(target: crate::telemetry::facade::TARGET_BOOT, "warning: cannot read the durable event epoch, keeping replay-floor tombstones: {e}");
            return;
        }
    };
    let r = Retention { epoch: &epoch, trimmed_to, boot_seq, resumable: resumable.as_deref() };
    let lock = |path: &str, body: &mut dyn FnMut() -> std::io::Result<()>| {
        coordinator
            .with_locks(&[path], &mut || body().map_err(|e| crate::wasm_exec::InvokeError::Trap(e.to_string())))
            .map_err(|e| std::io::Error::other(e.to_string()))
    };
    if let Err(e) = sweep_tombstones_locked(store, &r, &lock) {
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
    fn a_corrupt_mark_withholds_everything() {
        assert_eq!(mark_seq(&attrs(Some("nocolon")), "e", 0), u64::MAX);
        assert_eq!(mark_seq(&attrs(Some("e:x")), "e", 0), u64::MAX);
        let mut a = Attrs::new();
        a.insert(ATTR.to_string(), serde_json::json!(5));
        assert_eq!(mark_seq(&a, "e", 0), u64::MAX);
    }

    #[test]
    fn a_replay_starts_after_the_highest_term() {
        assert_eq!(replay_start(4, &[]), 4);
        assert_eq!(replay_start(4, &[2]), 4);
        assert_eq!(replay_start(4, &[9, 6]), 9);
    }
}
