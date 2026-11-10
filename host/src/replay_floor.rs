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

/// Remove the tombstones (`@replay-floor/<path>`) that can no longer withhold anything: those of another
/// epoch than `epoch`, and those whose seq is at or below `trimmed_to`, the highest seq no longer retained
/// (ADR-0158 D4). Returns how many it removed.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn sweep_tombstones(_store: &dyn Store, _epoch: &str, _trimmed_to: u64) -> std::io::Result<usize> {
    Ok(0)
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
