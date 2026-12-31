//! The exact record of removed property declarations, kept while a call older than the removal runs: a chain of
//! one link per removal, of which the registry holds the open end. A link no call reaches is freed.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use super::Seg;

/// One place on the trail, filled by the removal made there.
#[derive(Default)]
struct Link {
    removal: OnceLock<Removal>,
}

struct Removal {
    /// The pattern of the definition that declared the names.
    pattern: Vec<Seg>,
    names: Vec<String>,
    next: Arc<Link>,
}

/// The end of the trail when it was taken; every later removal is reached from it.
#[derive(Default)]
pub(crate) struct TrailMark(Arc<Link>);

/// The open end.
#[derive(Default)]
pub(super) struct Trail(Mutex<Arc<Link>>);

impl Trail {
    pub(super) fn mark(&self) -> TrailMark {
        TrailMark(self.end().clone())
    }

    pub(super) fn push(&self, pattern: &[Seg], names: Vec<String>) {
        let mut end = self.end();
        let next = Arc::<Link>::default();
        // A link is filled only here, under the lock, and then left behind, so this one is empty.
        let _ = end.removal.set(Removal { pattern: pattern.to_vec(), names, next: next.clone() });
        *end = next;
    }

    fn end(&self) -> MutexGuard<'_, Arc<Link>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl TrailMark {
    /// Whether a removal since this mark held `name` on a pattern `covers` accepts.
    pub(super) fn removed(&self, name: &str, covers: impl Fn(&[Seg]) -> bool) -> bool {
        std::iter::successors(self.0.removal.get(), |r| r.next.removal.get())
            .any(|r| r.names.iter().any(|n| n == name) && covers(&r.pattern))
    }
}

/// Freed in a loop: dropping a long chain link by link would recurse once per removal.
impl Drop for Link {
    fn drop(&mut self) {
        let mut next = self.removal.take().map(|r| r.next);
        while let Some(link) = next {
            // Only the last holder of a link goes past it; that link then drops empty.
            next = Arc::into_inner(link).and_then(|mut l| l.removal.take()).map(|r| r.next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(trail: &Trail, name: &str) {
        trail.push(&[Seg::Lit("a".into())], vec![name.to_string()]);
    }

    #[test]
    fn a_mark_sees_only_what_was_removed_after_it() {
        let trail = Trail::default();
        let before = trail.mark();
        push(&trail, "x");
        let after = trail.mark();
        assert!(before.removed("x", |_| true));
        assert!(!after.removed("x", |_| true));
        assert!(!before.removed("y", |_| true), "another name");
        assert!(!before.removed("x", |_| false), "a pattern that does not cover");
        push(&trail, "y");
        assert!(before.removed("y", |_| true) && after.removed("y", |_| true));
    }

    #[test]
    fn what_no_mark_reaches_is_freed() {
        let trail = Trail::default();
        let older = trail.mark();
        push(&trail, "x");
        let newer = trail.mark();
        push(&trail, "y");
        let (first, second) = (Arc::downgrade(&older.0), Arc::downgrade(&newer.0));
        drop(older);
        assert!(first.upgrade().is_none(), "no mark reaches the first link");
        assert!(second.upgrade().is_some());
        drop(newer);
        assert!(second.upgrade().is_none());
    }

    #[test]
    fn a_long_chain_is_freed_without_recursion() {
        let trail = Trail::default();
        let mark = trail.mark();
        for _ in 0..100_000 {
            push(&trail, "x");
        }
        let oldest = Arc::downgrade(&mark.0);
        drop(mark);
        assert!(oldest.upgrade().is_none());
    }
}
