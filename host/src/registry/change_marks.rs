//! Which declarations changed, by property name and the first literal segment of their pattern, so a running
//! call can tell whether a value it loaded may predate the rule now in force.

use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

/// The table's size in the server.
const SERVED_SLOTS: usize = 1024;

/// Two keys that share a slot cost a store read. Larger under test, so no case meets that by chance.
const SLOTS: usize = if cfg!(test) { 1 << 16 } else { SERVED_SLOTS };

#[cfg(not(test))]
type Keys = std::collections::hash_map::RandomState;
#[cfg(test)]
type Keys = std::hash::BuildHasherDefault<std::collections::hash_map::DefaultHasher>;

pub(super) struct Marks {
    /// The number of the last change.
    last: AtomicU64,
    /// The number of the last change of each key.
    slots: Box<[AtomicU64]>,
    keys: Keys,
}

impl Default for Marks {
    fn default() -> Self {
        Self::sized(SLOTS)
    }
}

impl Marks {
    fn sized(slots: usize) -> Self {
        Self { last: AtomicU64::new(0), slots: (0..slots).map(|_| AtomicU64::new(0)).collect(), keys: Keys::default() }
    }

    pub(super) fn last(&self) -> u64 {
        self.last.load(SeqCst)
    }

    /// Marks the names of one change. `first` is the pattern's first segment where it is a literal; a wildcard
    /// or the root has none. The caller holds the registry's write lock.
    pub(super) fn set<'a>(&self, first: Option<&str>, names: impl Iterator<Item = &'a str>) {
        let number = self.last() + 1;
        let mut any = false;
        for name in names {
            self.slot(first, name).fetch_max(number, SeqCst);
            any = true;
        }
        // Last, so a number noted while the names are marked is older than the change.
        if any {
            self.last.fetch_max(number, SeqCst);
        }
    }

    /// Whether a change above `noted` marked `name` for a path whose first segment is `first`.
    pub(super) fn changed_since(&self, first: Option<&str>, name: &str, noted: u64) -> bool {
        self.last() > noted
            && (self.slot(None, name).load(SeqCst) > noted
                || first.is_some() && self.slot(first, name).load(SeqCst) > noted)
    }

    fn slot(&self, first: Option<&str>, name: &str) -> &AtomicU64 {
        let i = self.keys.hash_one((name, first)) as usize % self.slots.len();
        &self.slots[i]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `a_shared_slot_only_reports_a_change`: two keys in one slot answer "changed" for each other, and never
    /// "unchanged" for the key that did change.
    #[test]
    fn a_shared_slot_only_reports_a_change() {
        let marks = Marks::sized(1);
        let before = marks.last();
        marks.set(Some("a"), ["x"].into_iter());
        assert!(marks.changed_since(Some("a"), "x", before));
        assert!(marks.changed_since(Some("b"), "y", before));
        assert!(!marks.changed_since(Some("a"), "x", marks.last()));
    }

    /// `a_number_noted_during_a_change_is_older_than_it`: every name of the change answers "changed" to it.
    #[test]
    fn a_number_noted_during_a_change_is_older_than_it() {
        let marks = Marks::default();
        let mut noted = Vec::new();
        marks.set(Some("a"), ["x", "y"].into_iter().inspect(|_| noted.push(marks.last())));
        assert_eq!(noted.len(), 2, "control: a number was noted beside each name");
        for n in noted {
            assert!(marks.changed_since(Some("a"), "x", n) && marks.changed_since(Some("a"), "y", n));
        }
        let before = marks.last();
        marks.set(Some("a"), std::iter::empty());
        assert_eq!(marks.last(), before, "a change with no names takes no number");
    }

    #[test]
    fn the_served_table_reports_every_change_and_few_others() {
        let marks = Marks::sized(SERVED_SLOTS);
        let before = marks.last();
        let names: Vec<String> = (0..64).map(|i| format!("p{i}")).collect();
        assert!(names.iter().all(|n| !marks.changed_since(Some("a"), n, before)));
        marks.set(Some("a"), names.iter().map(String::as_str));
        assert!(names.iter().all(|n| marks.changed_since(Some("a"), n, before)));
        assert!(names.iter().all(|n| !marks.changed_since(Some("a"), n, marks.last())));
        let marks = Marks::sized(SERVED_SLOTS);
        marks.set(Some("a"), ["p"].into_iter());
        // Two slots are asked of each other name, so about 8 of 4096 share the one that is set.
        let shared = (0..4096).filter(|i| marks.changed_since(Some("a"), &format!("q{i}"), 0)).count();
        assert!(shared < 32, "{shared} of 4096 other names answer changed");
    }
}
