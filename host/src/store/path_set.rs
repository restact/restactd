//! The sorted set of object paths a listing holds while writers change the index (ADR-0218).

use std::borrow::Borrow;
use std::collections::{btree_set, BTreeSet};
use std::ops::RangeBounds;
use std::sync::Arc;

/// The most paths one write may have to copy from a set that a listing holds.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const CHUNK: usize = 1024;

#[cfg(test)]
thread_local! {
    static COPIED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The path strings this thread has copied to unshare a set since the last call.
#[cfg(test)]
pub(crate) fn copied_take() -> usize {
    COPIED.with(|c| c.replace(0))
}

#[derive(Clone, Default, Debug, PartialEq)]
pub(crate) struct PathSet(Arc<BTreeSet<String>>);

/// The paths of a [`PathSet`] within some bounds, in order. The default is empty.
#[derive(Default)]
pub(crate) struct Range<'a>(btree_set::Range<'a, String>);

impl<'a> Iterator for Range<'a> {
    type Item = &'a String;

    fn next(&mut self) -> Option<&'a String> {
        self.0.next()
    }
}

impl DoubleEndedIterator for Range<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back()
    }
}

impl PathSet {
    fn unshared(&mut self) -> &mut BTreeSet<String> {
        #[cfg(test)]
        if Arc::get_mut(&mut self.0).is_none() {
            COPIED.with(|c| c.set(c.get() + self.0.len()));
        }
        Arc::make_mut(&mut self.0)
    }

    pub(crate) fn insert(&mut self, path: String) -> bool {
        self.unshared().insert(path)
    }

    pub(crate) fn remove(&mut self, path: &str) -> bool {
        self.unshared().remove(path)
    }

    pub(crate) fn clear(&mut self) {
        *self = PathSet::default();
    }

    pub(crate) fn contains(&self, path: &str) -> bool {
        self.0.contains(path)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn iter(&self) -> btree_set::Iter<'_, String> {
        self.0.iter()
    }

    /// As `BTreeSet::range`.
    pub(crate) fn range<K: Ord + ?Sized, R: RangeBounds<K>>(&self, range: R) -> Range<'_>
    where
        String: Borrow<K>,
    {
        Range(self.0.range(range))
    }
}

impl<'a> IntoIterator for &'a PathSet {
    type Item = &'a String;
    type IntoIter = btree_set::Iter<'a, String>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl FromIterator<String> for PathSet {
    fn from_iter<I: IntoIterator<Item = String>>(paths: I) -> Self {
        PathSet(Arc::new(paths.into_iter().collect()))
    }
}
