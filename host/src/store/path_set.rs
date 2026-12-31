//! The sorted set of object paths a listing holds while writers change the index (ADR-0218).

use std::borrow::Borrow;
use std::ops::{Bound, RangeBounds};
use std::slice;
use std::sync::Arc;

/// The most paths in one chunk, and so about what one write copies from a set that a listing holds.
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

/// The paths of one chunk, copied first if another clone of the set holds them.
fn unshared(chunk: &mut Arc<Vec<String>>) -> &mut Vec<String> {
    #[cfg(test)]
    if Arc::get_mut(chunk).is_none() {
        COPIED.with(|c| c.set(c.get() + chunk.len()));
    }
    Arc::make_mut(chunk)
}

/// Sorted chunks, none empty or over [`CHUNK`]. A clone shares them all, and a write copies only the list
/// of chunks and the chunks it changes.
#[derive(Clone, Default)]
pub(crate) struct PathSet {
    chunks: Arc<Vec<Arc<Vec<String>>>>,
    len: usize,
}

/// The paths of a [`PathSet`] within some bounds, in order. The default is empty.
#[derive(Default)]
pub(crate) struct Range<'a> {
    /// What is left of the chunk each end is in.
    front: slice::Iter<'a, String>,
    back: slice::Iter<'a, String>,
    /// The whole chunks between them.
    between: slice::Iter<'a, Arc<Vec<String>>>,
}

impl<'a> Iterator for Range<'a> {
    type Item = &'a String;

    fn next(&mut self) -> Option<&'a String> {
        loop {
            if let Some(path) = self.front.next() {
                return Some(path);
            }
            match self.between.next() {
                Some(chunk) => self.front = chunk.iter(),
                None => return self.back.next(),
            }
        }
    }
}

impl DoubleEndedIterator for Range<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(path) = self.back.next_back() {
                return Some(path);
            }
            match self.between.next_back() {
                Some(chunk) => self.back = chunk.iter(),
                None => return self.front.next_back(),
            }
        }
    }
}

impl PathSet {
    /// The chunk that holds `path` or would, and where in it.
    fn find(&self, path: &str) -> (usize, Result<usize, usize>) {
        let after = self.chunks.partition_point(|c| c.last().is_some_and(|last| last.as_str() < path));
        // A path past them all belongs at the end of the last chunk.
        let i = after.min(self.chunks.len().saturating_sub(1));
        let at = self.chunks.get(i).map_or(Err(0), |c| c.binary_search_by(|p| p.as_str().cmp(path)));
        (i, at)
    }

    pub(crate) fn insert(&mut self, path: String) -> bool {
        let (i, Err(at)) = self.find(&path) else { return false };
        self.len += 1;
        let chunks = Arc::make_mut(&mut self.chunks);
        if chunks.is_empty() {
            chunks.push(Arc::new(vec![path]));
            return true;
        }
        let chunk = unshared(&mut chunks[i]);
        if chunk.len() < CHUNK {
            chunk.insert(at, path);
            return true;
        }
        let mut upper = chunk.split_off(CHUNK / 2);
        if at <= chunk.len() {
            chunk.insert(at, path);
        } else {
            upper.insert(at - chunk.len(), path);
        }
        chunks.insert(i + 1, Arc::new(upper));
        true
    }

    pub(crate) fn remove(&mut self, path: &str) -> bool {
        let (i, Ok(at)) = self.find(path) else { return false };
        self.len -= 1;
        let chunks = Arc::make_mut(&mut self.chunks);
        if chunks[i].len() == 1 {
            chunks.remove(i);
            return true;
        }
        let chunk = unshared(&mut chunks[i]);
        chunk.remove(at);
        let left = chunk.len();
        if left < CHUNK / 4 {
            // Small chunks are joined to a neighbour, so deletes do not leave a long list of them.
            let fits = |other: &Arc<Vec<String>>| other.len() + left <= CHUNK;
            let lower = if i > 0 && fits(&chunks[i - 1]) {
                Some(i - 1)
            } else {
                chunks.get(i + 1).is_some_and(fits).then_some(i)
            };
            if let Some(lower) = lower {
                let mut upper = chunks.remove(lower + 1);
                let upper = unshared(&mut upper);
                unshared(&mut chunks[lower]).append(upper);
            }
        }
        true
    }

    pub(crate) fn clear(&mut self) {
        *self = PathSet::default();
    }

    pub(crate) fn contains(&self, path: &str) -> bool {
        self.find(path).1.is_ok()
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn iter(&self) -> Range<'_> {
        Range { between: self.chunks.iter(), ..Range::default() }
    }

    /// Panics if a chunk is empty or over [`CHUNK`], the paths are out of order, or two neighbours are both
    /// small enough to have been joined. Returns the number of chunks.
    #[cfg(test)]
    #[track_caller]
    pub(crate) fn check(&self) -> usize {
        assert!(self.chunks.iter().all(|c| (1..=CHUNK).contains(&c.len())), "a chunk is empty or too long");
        assert!(self.iter().zip(self.iter().skip(1)).all(|(a, b)| a < b), "paths out of order");
        assert_eq!(self.chunks.iter().map(|c| c.len()).sum::<usize>(), self.len, "len");
        let small = |c: &Arc<Vec<String>>| c.len() < CHUNK / 4;
        assert!(!self.chunks.windows(2).any(|w| small(&w[0]) && small(&w[1])), "small neighbours not joined");
        self.chunks.len()
    }

    /// How many chunks this set does not share with `other`.
    #[cfg(test)]
    pub(crate) fn chunks_not_in(&self, other: &PathSet) -> usize {
        self.chunks.iter().filter(|c| !other.chunks.iter().any(|o| Arc::ptr_eq(c, o))).count()
    }

    /// The chunk and place of the first path `before` does not hold for; one chunk past the last if none.
    fn seek(&self, before: impl Fn(&String) -> bool) -> (usize, usize) {
        let i = self.chunks.partition_point(|c| c.last().is_some_and(&before));
        (i, self.chunks.get(i).map_or(0, |c| c.partition_point(&before)))
    }

    /// As `BTreeSet::range`, but bounds that cross give nothing instead of a panic.
    pub(crate) fn range<K: Ord + ?Sized, R: RangeBounds<K>>(&self, range: R) -> Range<'_>
    where
        String: Borrow<K>,
    {
        let (first, from) = match range.start_bound() {
            Bound::Included(k) => self.seek(|p| p.borrow() < k),
            Bound::Excluded(k) => self.seek(|p| p.borrow() <= k),
            Bound::Unbounded => (0, 0),
        };
        let (last, to) = match range.end_bound() {
            Bound::Included(k) => self.seek(|p| p.borrow() <= k),
            Bound::Excluded(k) => self.seek(|p| p.borrow() < k),
            Bound::Unbounded => (self.chunks.len(), 0),
        };
        if (first, from) >= (last, to) {
            return Range::default();
        }
        if first == last {
            return Range { front: self.chunks[first][from..to].iter(), ..Range::default() };
        }
        Range {
            front: self.chunks[first][from..].iter(),
            back: self.chunks.get(last).map_or_else(Default::default, |c| c[..to].iter()),
            between: self.chunks[first + 1..last].iter(),
        }
    }
}

impl PartialEq for PathSet {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}

impl std::fmt::Debug for PathSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

impl<'a> IntoIterator for &'a PathSet {
    type Item = &'a String;
    type IntoIter = Range<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl FromIterator<String> for PathSet {
    fn from_iter<I: IntoIterator<Item = String>>(paths: I) -> Self {
        let mut paths: Vec<String> = paths.into_iter().collect();
        // Linear on sorted input, the usual case.
        paths.sort_unstable();
        paths.dedup();
        let len = paths.len();
        let mut rest = paths.into_iter();
        let mut chunks = Vec::with_capacity(len.div_ceil(CHUNK));
        while rest.len() > 0 {
            chunks.push(Arc::new(rest.by_ref().take(CHUNK).collect()));
        }
        PathSet { chunks: Arc::new(chunks), len }
    }
}
